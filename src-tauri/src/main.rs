//! JKHostMC: panel para crear y hostear servidores de Minecraft.

// En la versión final no se abre una consola negra en Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod install;
mod backup;
mod java;
mod logs;
mod modrinth;
mod mrpack;
mod net;
mod perf;
mod players;
mod props;
mod configs;
mod history;
mod packs;
mod diagnose;
mod gamerules;
mod pregen;
mod remote;
mod stats;
mod upgrade;
mod worlds;
mod restart;
mod runtime;
mod settings;
mod tunnel;
mod util;

use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, Stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_stream::wrappers::BroadcastStream;

use runtime::{Ev, Meta, Server, Status};

pub struct App {
    pub data: PathBuf,
    pub http: reqwest::Client,
    pub cache: util::Cache,
    pub java_lock: tokio::sync::Mutex<()>,
    pub servers: StdMutex<HashMap<String, Arc<Server>>>,
    pub settings: StdMutex<settings::Settings>,
    pub tunnel: tunnel::TunnelState,
    pub remote: remote::RemoteState,
}
pub type AppState = Arc<App>;

const INDEX: &str = include_str!("../../web/index.html");
/// Pixelify Sans (licencia SIL OFL 1.1, ver web/fonts/OFL.txt).
const FONT: &[u8] = include_bytes!("../../web/fonts/PixelifySans.ttf");

// ---------- errores ----------

struct ApiError(anyhow::Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("{:#}", self.0) })),
        )
            .into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(e.into())
    }
}

type R<T> = Result<T, ApiError>;

macro_rules! bail {
    ($($t:tt)*) => {
        return Err(ApiError(anyhow::anyhow!($($t)*)))
    };
}

fn get_srv(app: &App, id: &str) -> R<Arc<Server>> {
    app.servers
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| ApiError(anyhow::anyhow!("No existe ese servidor")))
}

// ---------- versiones ----------

#[derive(Deserialize)]
struct VersionsQ {
    loader: String,
    #[serde(default)]
    snapshots: bool,
}

async fn versions(State(app): State<AppState>, Query(q): Query<VersionsQ>) -> R<Json<Value>> {
    let list = install::mc_versions(&app, &q.loader, q.snapshots).await?;
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct LoaderQ {
    loader: String,
    mc: String,
}

async fn loader_versions(State(app): State<AppState>, Query(q): Query<LoaderQ>) -> R<Json<Value>> {
    let lv = install::loader_versions(&app, &q.loader, &q.mc).await?;
    Ok(Json(serde_json::to_value(lv)?))
}

// ---------- servidores ----------

async fn list(State(app): State<AppState>) -> Json<Value> {
    let mut v: Vec<Value> = app
        .servers
        .lock()
        .unwrap()
        .values()
        .map(|s| s.info())
        .collect();
    v.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Json(json!(v))
}

async fn info(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    Ok(Json(get_srv(&app, &id)?.info()))
}

#[derive(Deserialize)]
struct CreateReq {
    name: String,
    mc: String,
    loader: String,
    loader_version: Option<String>,
    ram_mb: u32,
    #[serde(default)]
    eula: bool,
}

fn next_port(app: &App) -> u16 {
    let used: Vec<u16> = app
        .servers
        .lock()
        .unwrap()
        .values()
        .map(|s| s.meta().port)
        .collect();
    let mut p = 25565;
    while used.contains(&p) || std::net::TcpListener::bind(("0.0.0.0", p)).is_err() {
        p += 1;
    }
    p
}

async fn create(State(app): State<AppState>, Json(req): Json<CreateReq>) -> R<Json<Value>> {
    let srv = create_server(&app, req).await?;
    tokio::spawn(install::install(app.clone(), srv.clone()));
    Ok(Json(srv.info()))
}

/// Crea la carpeta y la ficha del servidor (sin instalar todavía).
async fn create_server(app: &AppState, req: CreateReq) -> Result<Arc<Server>, ApiError> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        bail!("Ponle un nombre al servidor");
    }
    if !install::LOADERS.contains(&req.loader.as_str()) {
        bail!("Tipo de servidor desconocido");
    }
    if req.mc.trim().is_empty() {
        bail!("Elige una versión de Minecraft");
    }
    let base = util::slug(&name);
    let mut id = base.clone();
    let mut n = 2;
    while app.servers.lock().unwrap().contains_key(&id) || app.data.join("servers").join(&id).exists() {
        id = format!("{base}-{n}");
        n += 1;
    }
    let dir = app.data.join("servers").join(&id);
    std::fs::create_dir_all(&dir)?;
    let java = install::java_major(app, &req.mc).await;
    let meta = Meta {
        id: id.clone(),
        name: name.clone(),
        mc: req.mc.trim().to_string(),
        loader: req.loader.clone(),
        loader_version: req.loader_version.filter(|v| !v.is_empty()),
        ram_mb: req.ram_mb.clamp(512, 65536),
        java,
        port: next_port(app),
        launch: None,
        installed: false,
        upnp: false,
        auto_restart: true,
        autostart: false,
        backup: Default::default(),
        restart: Default::default(),
        gamerule_names: Default::default(),
        pending_gamerules: Default::default(),
    };
    let srv = Server::new(dir.clone(), meta.clone());
    srv.save()?;
    let mut initial = BTreeMap::new();
    initial.insert("server-port".to_string(), meta.port.to_string());
    initial.insert("motd".to_string(), format!("{name} · JKHostMC"));
    props::update(&dir.join("server.properties"), &initial)?;
    if req.eula {
        write_eula(&dir)?;
    }
    app.servers.lock().unwrap().insert(id.clone(), srv.clone());
    Ok(srv)
}

// ---------- modpacks ----------

#[derive(Deserialize)]
struct PackSearchQ {
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: u32,
}

async fn modpack_search(State(app): State<AppState>, Query(q): Query<PackSearchQ>) -> R<Json<Value>> {
    Ok(Json(mrpack::search(&app, &q.q, q.offset).await?))
}

#[derive(Deserialize)]
struct PackReq {
    #[serde(default)]
    project: String,
    #[serde(default)]
    name: String,
    ram_mb: u32,
    #[serde(default)]
    eula: bool,
}

/// Crea un servidor a partir de un .mrpack ya descargado en `tmp`.
async fn create_from_pack(app: &AppState, tmp: std::path::PathBuf, name: String, ram_mb: u32, eula: bool) -> R<Json<Value>> {
    let info = match mrpack::info(&tmp) {
        Ok(i) => i,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    };
    let name = if name.trim().is_empty() { info.name.clone() } else { name };
    let srv = create_server(
        app,
        CreateReq { name, mc: info.mc, loader: info.loader, loader_version: info.loader_version, ram_mb, eula },
    )
    .await;
    let srv = match srv {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    std::fs::rename(&tmp, srv.dir.join(mrpack::PENDING))?;
    srv.log(format!("[JKHostMC] Modpack «{}» {}", info.name, info.version));
    tokio::spawn(install::install(app.clone(), srv.clone()));
    Ok(Json(srv.info()))
}

async fn modpack_create(State(app): State<AppState>, Json(req): Json<PackReq>) -> R<Json<Value>> {
    std::fs::create_dir_all(app.data.join("tmp"))?;
    let tmp = app.data.join("tmp").join(format!("pack-{}.mrpack", std::process::id()));
    mrpack::download(&app, &req.project, &tmp).await?;
    create_from_pack(&app, tmp, req.name, req.ram_mb, req.eula).await
}

#[derive(Deserialize)]
struct PackUploadQ {
    #[serde(default)]
    name: String,
    ram_mb: u32,
    #[serde(default)]
    eula: bool,
}

async fn modpack_upload(
    State(app): State<AppState>,
    Query(q): Query<PackUploadQ>,
    body: axum::body::Bytes,
) -> R<Json<Value>> {
    std::fs::create_dir_all(app.data.join("tmp"))?;
    let tmp = app.data.join("tmp").join(format!("upload-{}.mrpack", std::process::id()));
    std::fs::write(&tmp, &body)?;
    create_from_pack(&app, tmp, q.name, q.ram_mb, q.eula).await
}

async fn friends_pack(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(mrpack::friends_pack(&app, &srv).await?))
}

fn write_eula(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(
        dir.join("eula.txt"),
        "# Aceptado desde JKHostMC por el usuario (https://aka.ms/MinecraftEULA)\neula=true\n",
    )
}

async fn reinstall(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de reinstalarlo");
    }
    tokio::spawn(install::install(app.clone(), srv.clone()));
    Ok(Json(json!({ "ok": true })))
}

async fn start(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    runtime::start(&app, &srv).await?;
    Ok(Json(srv.info()))
}

async fn stop(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    runtime::stop(&srv).await?;
    Ok(Json(srv.info()))
}

async fn kill(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    srv.log("[JKHostMC] Cierre forzado por el usuario.");
    srv.force_kill();
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct CmdReq {
    cmd: String,
}

async fn command(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CmdReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let cmd = req.cmd.trim().trim_start_matches('/');
    if cmd.is_empty() {
        return Ok(Json(json!({ "ok": true })));
    }
    srv.log(format!("> {cmd}"));
    srv.send(cmd).await?;
    if cmd == "stop" {
        srv.set_status(Status::Stopping);
    }
    Ok(Json(json!({ "ok": true })))
}

async fn eula(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    write_eula(&srv.dir)?;
    let _ = srv.tx.send(Ev::Status);
    Ok(Json(srv.info()))
}

async fn delete(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de borrarlo");
    }
    app.servers.lock().unwrap().remove(&id);
    tokio::fs::remove_dir_all(&srv.dir).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct MetaReq {
    name: Option<String>,
    ram_mb: Option<u32>,
    upnp: Option<bool>,
    auto_restart: Option<bool>,
    autostart: Option<bool>,
    backup: Option<runtime::BackupCfg>,
    restart: Option<restart::RestartCfg>,
}

async fn update_meta(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<MetaReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    {
        let mut m = srv.meta.lock().unwrap();
        if let Some(n) = req.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
            m.name = n;
        }
        if let Some(r) = req.ram_mb {
            m.ram_mb = r.clamp(512, 65536);
        }
        if let Some(u) = req.upnp {
            m.upnp = u;
        }
        if let Some(v) = req.auto_restart {
            m.auto_restart = v;
        }
        if let Some(v) = req.autostart {
            m.autostart = v;
        }
        if let Some(mut b) = req.backup {
            b.hours = b.hours.clamp(1, 168);
            b.keep = b.keep.clamp(1, 100);
            m.backup = b;
        }
        if let Some(mut r) = req.restart {
            restart::normalize(&mut r);
            m.restart = r;
        }
    }
    srv.save()?;
    let _ = srv.tx.send(Ev::Status);
    Ok(Json(srv.info()))
}

// ---------- server.properties ----------

async fn get_props(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(json!(props::read(&srv.dir.join("server.properties")))))
}

async fn put_props(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(changes): Json<BTreeMap<String, String>>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    if let Some(p) = changes.get("server-port") {
        let port: u16 = p
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("El puerto debe ser un número entre 1 y 65535"))?;
        srv.meta.lock().unwrap().port = port;
        srv.save()?;
    }
    props::update(&srv.dir.join("server.properties"), &changes)?;
    Ok(Json(json!(props::read(&srv.dir.join("server.properties")))))
}

// ---------- mods / plugins ----------

#[derive(Deserialize)]
struct FileQ {
    folder: String,
    name: Option<String>,
}

fn folder_path(srv: &Server, folder: &str) -> R<PathBuf> {
    match folder {
        "mods" | "plugins" | "config" | "world" => Ok(srv.dir.join(folder)),
        "" | "root" => Ok(srv.dir.clone()),
        _ => Err(ApiError(anyhow::anyhow!("Carpeta no permitida"))),
    }
}

async fn list_files(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<FileQ>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let dir = folder_path(&srv, &q.folder)?;
    let mut files = vec![];
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let md = e.metadata()?;
            if md.is_file() {
                files.push(json!({
                    "name": e.file_name().to_string_lossy(),
                    "size": md.len(),
                }));
            }
        }
    }
    files.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .cmp(&b["name"].as_str().unwrap_or("").to_lowercase())
    });
    Ok(Json(json!(files)))
}

async fn upload_file(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<FileQ>,
    body: Bytes,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let name = q.name.unwrap_or_default();
    if !util::safe_file_name(&name) || !(name.ends_with(".jar") || name.ends_with(".zip")) {
        bail!("Solo se pueden subir archivos .jar o .zip");
    }
    let dir = folder_path(&srv, &q.folder)?;
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(dir.join(&name), &body).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_file(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<FileQ>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let name = q.name.unwrap_or_default();
    if !util::safe_file_name(&name) {
        bail!("Nombre no válido");
    }
    let dir = folder_path(&srv, &q.folder)?;
    tokio::fs::remove_file(dir.join(&name)).await?;
    modrinth::forget_file(&srv, &name);
    Ok(Json(json!({ "ok": true })))
}

async fn open_folder(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<FileQ>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let dir = folder_path(&srv, &q.folder)?;
    std::fs::create_dir_all(&dir)?;
    open::that_detached(&dir)?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- preferencias ----------

fn public_settings(s: &settings::Settings) -> Value {
    let mut v = json!(s);
    if let Some(o) = v.as_object_mut() {
        o.remove("remote_hash");
        o.remove("remote_salt");
    }
    v
}

async fn settings_get(State(app): State<AppState>) -> Json<Value> {
    let s = app.settings.lock().unwrap().clone();
    Json(public_settings(&s))
}

#[derive(Deserialize)]
struct SettingsReq {
    close_to_tray: Option<bool>,
    start_with_windows: Option<bool>,
}

async fn settings_put(State(app): State<AppState>, Json(req): Json<SettingsReq>) -> R<Json<Value>> {
    if let Some(on) = req.start_with_windows {
        settings::set_autostart(on)?;
    }
    let s = {
        let mut s = app.settings.lock().unwrap();
        if let Some(v) = req.close_to_tray {
            s.close_to_tray = v;
        }
        s.start_with_windows = settings::autostart_enabled();
        s.clone()
    };
    settings::save(&app.data, &s)?;
    Ok(Json(public_settings(&s)))
}

// ---------- acceso desde el móvil ----------

async fn remote_get(State(app): State<AppState>) -> Json<Value> {
    Json(remote::status(&app))
}

#[derive(Deserialize)]
struct RemoteReq {
    enabled: Option<bool>,
    password: Option<String>,
    port: Option<u16>,
}

async fn remote_put(State(app): State<AppState>, Json(req): Json<RemoteReq>) -> R<Json<Value>> {
    let s = {
        let mut s = app.settings.lock().unwrap();
        if let Some(p) = req.password.as_deref().filter(|p| !p.is_empty()) {
            remote::set_password(&mut s, p)?;
        }
        if let Some(p) = req.port {
            s.remote_port = remote::port_ok(p)?;
        }
        if let Some(e) = req.enabled {
            if e && s.remote_hash.is_none() {
                bail!("Pon una contraseña antes de activar el acceso desde el móvil");
            }
            s.remote_enabled = e;
        }
        s.clone()
    };
    settings::save(&app.data, &s)?;
    if req.password.is_some() {
        remote::logout_all(&app);
    }
    remote::apply(&app, router(app.clone())).await?;
    Ok(Json(remote::status(&app)))
}

async fn remote_logout_all(State(app): State<AppState>) -> Json<Value> {
    remote::logout_all(&app);
    Json(remote::status(&app))
}

// ---------- mundos ----------

async fn worlds_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let s2 = srv.clone();
    Ok(Json(tokio::task::spawn_blocking(move || worlds::list(&s2)).await?))
}

#[derive(Deserialize)]
struct WorldReq {
    action: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    seed: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    activate: bool,
}

async fn worlds_post(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<WorldReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let s2 = srv.clone();
    let msg = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        Ok(match req.action.as_str() {
            "switch" => { worlds::switch(&s2, &req.name)?; format!("Ahora el mundo activo es «{}».", req.name) }
            "create" => { worlds::create(&s2, &req.name, &req.seed, &req.kind)?; format!("Mundo «{}» preparado: se creará al iniciar el servidor.", req.name.trim()) }
            "delete" => { worlds::delete(&s2, &req.name)?; format!("Mundo «{}» borrado.", req.name) }
            "import_save" => { let n = worlds::import_save(&s2, &req.folder, req.activate)?; format!("Mundo importado como «{n}».") }
            _ => anyhow::bail!("Acción desconocida"),
        })
    })
    .await??;
    let _ = srv.tx.send(Ev::Status);
    Ok(Json(json!({ "message": msg })))
}

#[derive(Deserialize)]
struct WorldUploadQ {
    #[serde(default)]
    name: String,
    #[serde(default)]
    activate: bool,
}

async fn worlds_upload(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<WorldUploadQ>,
    body: axum::body::Body,
) -> R<Json<Value>> {
    use tokio::io::AsyncWriteExt;
    let srv = get_srv(&app, &id)?;
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de importar un mundo");
    }
    std::fs::create_dir_all(app.data.join("tmp"))?;
    let tmp = app.data.join("tmp").join(format!("mundo-{id}.zip"));
    let mut f = tokio::fs::File::create(&tmp).await?;
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("La subida se cortó: {e}"))?;
        total += chunk.len() as u64;
        if total > 8 * 1024 * 1024 * 1024 {
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            bail!("El archivo es demasiado grande (más de 8 GB)");
        }
        f.write_all(&chunk).await?;
    }
    f.flush().await?;
    drop(f);
    let s2 = srv.clone();
    let t2 = tmp.clone();
    let res = tokio::task::spawn_blocking(move || worlds::import_zip(&s2, &t2, &q.name, q.activate)).await?;
    let _ = std::fs::remove_file(&tmp);
    let n = res?;
    let _ = srv.tx.send(Ev::Status);
    Ok(Json(json!({ "message": format!("Mundo importado como «{n}».") })))
}

#[derive(Deserialize)]
struct DupReq {
    #[serde(default)]
    name: String,
}

async fn duplicate(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<DupReq>) -> R<Json<Value>> {
    let src = get_srv(&app, &id)?;
    if src.status() != Status::Stopped {
        bail!("Detén el servidor antes de duplicarlo, para que el mundo se copie entero");
    }
    let m = src.meta();
    let name = match req.name.trim() {
        "" => format!("{} (copia)", m.name),
        n => n.to_string(),
    };
    let base = util::slug(&name);
    let mut new_id = base.clone();
    let mut n = 2;
    while app.servers.lock().unwrap().contains_key(&new_id) || app.data.join("servers").join(&new_id).exists() {
        new_id = format!("{base}-{n}");
        n += 1;
    }
    let dir = app.data.join("servers").join(&new_id);
    src.log(format!("[JKHostMC] Duplicando en «{name}»…"));
    let (s2, d2) = (src.clone(), dir.clone());
    if let Err(e) = tokio::task::spawn_blocking(move || worlds::duplicate_files(&s2, &d2)).await? {
        let _ = std::fs::remove_dir_all(&dir);
        bail!("No se pudo copiar: {e:#}");
    }
    let mut meta = m.clone();
    meta.id = new_id.clone();
    meta.name = name.clone();
    meta.port = next_port(&app);
    meta.autostart = false;
    meta.upnp = false;
    let srv = Server::new(dir.clone(), meta.clone());
    srv.save()?;
    let mut ch = BTreeMap::new();
    ch.insert("server-port".to_string(), meta.port.to_string());
    props::update(&dir.join("server.properties"), &ch)?;
    srv.log(format!("[JKHostMC] Copia de «{}» creada.", m.name));
    app.servers.lock().unwrap().insert(new_id, srv.clone());
    src.log(format!("[JKHostMC] ✔ Duplicado como «{name}» (puerto {}).", meta.port));
    Ok(Json(srv.info()))
}

// ---------- reglas del juego, estadísticas, pregenerar, versión ----------

async fn gamerules_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(gamerules::get(&srv).await))
}

#[derive(Deserialize)]
struct RuleReq {
    key: String,
    value: String,
}

async fn gamerules_set(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<RuleReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let msg = gamerules::set(&srv, &req.key, &req.value).await?;
    Ok(Json(json!({ "message": msg })))
}

async fn stats_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    if srv.status() == Status::Running {
        // Guarda las estadísticas de quien está conectado antes de leerlas.
        let _ = srv.command_capture("save-all", Duration::from_millis(1500)).await;
    }
    let s2 = srv.clone();
    Ok(Json(tokio::task::spawn_blocking(move || stats::read(&s2)).await?))
}

async fn pregen_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(pregen::status(&srv)))
}

#[derive(Deserialize)]
struct PregenReq {
    action: String,
    #[serde(default)]
    radius: u32,
}

async fn pregen_post(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<PregenReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    match req.action.as_str() {
        "install" => pregen::install(&app, &srv).await?,
        "start" => pregen::start(&srv, req.radius).await?,
        "cancel" => pregen::cancel(&srv).await?,
        _ => bail!("Acción desconocida"),
    }
    Ok(Json(pregen::status(&srv)))
}

#[derive(Deserialize)]
struct UpgradeReq {
    mc: String,
}

async fn upgrade_check(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<UpgradeReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(upgrade::check(&app, &srv, req.mc.trim()).await?))
}

async fn upgrade_apply(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<UpgradeReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    if srv.status() != Status::Stopped {
        bail!("Detén el servidor antes de cambiar de versión");
    }
    let (a, s, mc) = (app.clone(), srv.clone(), req.mc.trim().to_string());
    tokio::spawn(async move {
        if let Err(e) = upgrade::apply(a, s.clone(), mc).await {
            s.log(format!("[JKHostMC] ✖ No se pudo cambiar de versión: {e:#}"));
        }
    });
    Ok(Json(json!({ "ok": true })))
}

// ---------- túnel ----------

async fn tunnel_get(State(app): State<AppState>) -> Json<Value> {
    Json(tunnel::status(&app))
}

async fn tunnel_start(State(app): State<AppState>) -> R<Json<Value>> {
    tunnel::start(&app).await?;
    Ok(Json(tunnel::status(&app)))
}

async fn tunnel_stop(State(app): State<AppState>) -> Json<Value> {
    tunnel::stop(&app);
    Json(tunnel::status(&app))
}

#[derive(Deserialize)]
struct TunnelCfg {
    address: Option<String>,
    autostart: Option<bool>,
}

async fn tunnel_cfg(State(app): State<AppState>, Json(req): Json<TunnelCfg>) -> R<Json<Value>> {
    let s = {
        let mut s = app.settings.lock().unwrap();
        if let Some(a) = req.address {
            let a = a.trim().to_string();
            if a.len() > 120 || a.chars().any(|c| c.is_whitespace() || c == '<' || c == '>') {
                bail!("Esa dirección no parece válida");
            }
            s.tunnel_address = (!a.is_empty()).then_some(a);
        }
        if let Some(v) = req.autostart {
            s.tunnel_autostart = v;
        }
        s.clone()
    };
    settings::save(&app.data, &s)?;
    Ok(Json(tunnel::status(&app)))
}

// ---------- rendimiento ----------

#[derive(Deserialize)]
struct PerfFix {
    action: String,
}

async fn perf_fix(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<PerfFix>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let msg = match req.action.as_str() {
        "view_distance" => {
            let p = props::read(&srv.dir.join("server.properties"));
            let num = |k: &str| p.get(k).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(10);
            let mut ch = BTreeMap::new();
            ch.insert("view-distance".to_string(), num("view-distance").min(8).to_string());
            ch.insert("simulation-distance".to_string(), num("simulation-distance").min(6).to_string());
            props::update(&srv.dir.join("server.properties"), &ch)?;
            perf::dismiss(&srv);
            if srv.status() == Status::Stopped { "Distancias bajadas.".to_string() } else { "Distancias bajadas: se aplicarán al reiniciar el servidor.".to_string() }
        }
        "dismiss" => {
            perf::dismiss(&srv);
            "Aviso ocultado.".to_string()
        }
        _ => bail!("Acción desconocida"),
    };
    Ok(Json(json!({ "message": msg })))
}

// ---------- paquetes de datos y de recursos ----------

#[derive(Deserialize)]
struct PackKindQ {
    kind: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: u32,
}

async fn packs_search(State(app): State<AppState>, Path(id): Path<String>, Query(q): Query<PackKindQ>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(packs::search(&app, &srv, &q.kind, &q.q, q.offset).await?))
}

async fn datapacks_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(json!({ "packs": packs::list_datapacks(&srv), "disabled": packs::list_disabled(&srv), "world": worlds::active(&srv) })))
}

#[derive(Deserialize)]
struct DatapackReq {
    action: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    name: String,
}

async fn datapacks_post(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<DatapackReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let msg = match req.action.as_str() {
        "install" => {
            let t = packs::install_datapack(&app, &srv, &req.project).await?;
            format!("«{t}» instalado.")
        }
        "remove" => {
            packs::remove_datapack(&srv, &req.name)?;
            "Paquete quitado.".to_string()
        }
        "disable" | "enable" => {
            packs::set_datapack_enabled(&srv, &req.name, req.action == "enable")?;
            if req.action == "enable" { "Paquete activado.".to_string() } else { "Paquete desactivado (no se ha borrado).".to_string() }
        }
        "reload" => {
            if srv.status() != Status::Running {
                bail!("El servidor tiene que estar encendido");
            }
            // «minecraft:reload» recarga los paquetes de datos; en Paper, «reload» a secas
            // recargaría todos los plugins.
            srv.send("minecraft:reload").await?;
            "Recargando los paquetes de datos en el servidor…".to_string()
        }
        _ => bail!("Acción desconocida"),
    };
    let running = srv.status() == Status::Running;
    Ok(Json(json!({
        "message": if running && req.action != "reload" { format!("{msg} Pulsa «Aplicar ahora» o reinicia para que el mundo lo cargue.") } else { msg },
        "packs": packs::list_datapacks(&srv),
        "disabled": packs::list_disabled(&srv),
    })))
}

#[derive(Deserialize)]
struct NameQ {
    name: String,
}

async fn datapack_upload(State(app): State<AppState>, Path(id): Path<String>, Query(q): Query<NameQ>, body: Bytes) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    packs::add_datapack_zip(&srv, &q.name, &body)?;
    Ok(Json(json!({ "packs": packs::list_datapacks(&srv), "disabled": packs::list_disabled(&srv) })))
}

async fn resourcepack_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(packs::resource_pack(&srv)))
}

#[derive(Deserialize)]
struct ResourcePackReq {
    action: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    prompt: String,
}

async fn resourcepack_post(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<ResourcePackReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let msg = match req.action.as_str() {
        "modrinth" => format!("Paquete «{}» puesto.", packs::use_modrinth(&app, &srv, &req.project, req.required, &req.prompt).await?),
        "link" => format!("Paquete «{}» comprobado y puesto.", packs::use_link(&app, &srv, &req.url, req.required, &req.prompt).await?),
        "options" => {
            packs::update_options(&srv, req.required, &req.prompt)?;
            "Opciones guardadas.".to_string()
        }
        "clear" => {
            packs::clear_resource_pack(&srv)?;
            "Paquete de recursos quitado.".to_string()
        }
        _ => bail!("Acción desconocida"),
    };
    let msg = if srv.status() == Status::Stopped { msg } else { format!("{msg} Se aplicará al reiniciar el servidor.") };
    Ok(Json(json!({ "message": msg, "pack": packs::resource_pack(&srv) })))
}

// ---------- historial del chat ----------

#[derive(Deserialize)]
struct HistoryQ {
    #[serde(default)]
    q: String,
    #[serde(default)]
    player: String,
    #[serde(default)]
    day: String,
    #[serde(default)]
    kind: String,
}

async fn history_get(State(app): State<AppState>, Path(id): Path<String>, Query(q): Query<HistoryQ>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(tokio::task::spawn_blocking(move || history::search(&srv, &q.q, &q.player, &q.day, &q.kind)).await?))
}

async fn history_summary(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(tokio::task::spawn_blocking(move || history::summary(&srv)).await?))
}

// ---------- diagnóstico de caídas ----------

async fn diagnosis_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(json!({ "last": diagnose::last(&srv), "disabled": diagnose::disabled(&srv) })))
}

#[derive(Deserialize)]
struct DiagReq {
    #[serde(default)]
    report: Option<String>,
}

async fn diagnosis_run(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<DiagReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let report = match req.report.as_deref() {
        Some(n) => {
            let n = n.trim_start_matches("crash-reports/");
            if !util::safe_file_name(n) {
                bail!("Informe no válido");
            }
            let p = srv.dir.join("crash-reports").join(n);
            if !p.is_file() {
                bail!("Ese informe ya no está");
            }
            Some(p)
        }
        None => None,
    };
    let s2 = srv.clone();
    let d = tokio::task::spawn_blocking(move || diagnose::run(&s2, report.as_deref(), None)).await?;
    Ok(Json(json!({ "last": d, "disabled": diagnose::disabled(&srv) })))
}

async fn diagnosis_dismiss(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    diagnose::forget(&srv);
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ToggleReq {
    file: String,
    enable: bool,
}

async fn mods_toggle(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<ToggleReq>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    diagnose::set_enabled(&srv, &req.file, req.enable)?;
    Ok(Json(json!({ "disabled": diagnose::disabled(&srv) })))
}

// ---------- configuración de mods ----------

async fn configs_list(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let s2 = srv.clone();
    Ok(Json(tokio::task::spawn_blocking(move || configs::list(&s2)).await?))
}

#[derive(Deserialize)]
struct CfgQ {
    path: String,
}

async fn config_read(State(app): State<AppState>, Path(id): Path<String>, Query(q): Query<CfgQ>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(configs::read(&srv, &q.path)?))
}

#[derive(Deserialize)]
struct CfgWrite {
    path: String,
    content: String,
    #[serde(default)]
    force: bool,
}

async fn config_write(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<CfgWrite>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let msg = configs::write(&srv, &req.path, &req.content, req.force)?;
    Ok(Json(json!({ "message": msg, "backups": configs::backups(&srv, &req.path) })))
}

#[derive(Deserialize)]
struct CfgRestore {
    path: String,
    name: String,
}

async fn config_restore(State(app): State<AppState>, Path(id): Path<String>, Json(req): Json<CfgRestore>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    configs::restore(&srv, &req.path, &req.name)?;
    Ok(Json(configs::read(&srv, &req.path)?))
}

async fn perf_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let mut v = perf::get(&srv);
    v["advice"] = json!(perf::advice(&srv));
    Ok(Json(v))
}

async fn perf_tps(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(perf::measure(&srv).await?))
}

// ---------- registros ----------

async fn logs_list(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(json!({
        "files": logs::list(&srv.dir),
        "alerts": logs::alerts(&srv.dir),
    })))
}

#[derive(Deserialize)]
struct LogQ {
    name: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    problems: bool,
}

async fn logs_read(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<LogQ>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let dir = srv.dir.clone();
    let v = tokio::task::spawn_blocking(move || logs::read(&dir, &q.name, &q.q, q.problems))
        .await
        .map_err(|e| anyhow::anyhow!(e))??;
    Ok(Json(v))
}

#[derive(Deserialize)]
struct AlertsReq {
    #[serde(default)]
    clear: bool,
}

async fn alerts_seen(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AlertsReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    if req.clear {
        logs::clear_alerts(&srv.dir);
    } else {
        logs::mark_seen(&srv.dir);
    }
    let _ = srv.tx.send(Ev::Status);
    Ok(Json(json!({ "ok": true })))
}

// ---------- reinicios ----------

#[derive(Deserialize)]
struct RestartReq {
    #[serde(default)]
    countdown: i64,
}

async fn restart_now(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RestartReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    restart::request(&srv, req.countdown)?;
    Ok(Json(json!({ "ok": true })))
}

async fn restart_cancel(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    restart::cancel(&srv).await?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- jugadores ----------

async fn players_get(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(players::state(&srv)))
}

#[derive(Deserialize)]
struct PlayerReq {
    action: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    reason: String,
}

async fn players_post(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PlayerReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let msg = players::action(&app, &srv, &req.action, &req.name, &req.reason).await?;
    let mut st = players::state(&srv);
    st["message"] = msg.into();
    Ok(Json(st))
}

// ---------- copias de seguridad ----------

async fn backups_list(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(json!({
        "items": backup::list(&app, &srv),
        "folder": backup::dir(&app, &srv),
    })))
}

async fn backups_create(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let name = backup::create(&app, &srv, "manual").await?;
    Ok(Json(json!({ "name": name })))
}

#[derive(Deserialize)]
struct BackupName {
    name: String,
}

async fn backups_restore(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<BackupName>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    backup::restore(&app, &srv, &req.name).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn backups_delete(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<BackupName>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    backup::delete(&app, &srv, &q.name)?;
    Ok(Json(json!({ "ok": true })))
}

async fn backups_open(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let d = backup::dir(&app, &srv);
    std::fs::create_dir_all(&d)?;
    open::that_detached(&d)?;
    Ok(Json(json!({ "ok": true })))
}

// ---------- Modrinth ----------

async fn mods_updates(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(modrinth::check_updates(&app, &srv).await?))
}

#[derive(Deserialize)]
struct UpdateReq {
    file: String,
    version_id: String,
}

async fn mods_update(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let title = modrinth::apply_update(&app, &srv, &req.file, &req.version_id).await?;
    Ok(Json(json!({ "title": title })))
}

#[derive(Deserialize)]
struct SearchQ {
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: u32,
}

async fn modrinth_search(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<SearchQ>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    Ok(Json(modrinth::search(&app, &srv, &q.q, q.offset).await?))
}

#[derive(Deserialize)]
struct InstallReq {
    project: String,
}

async fn modrinth_install(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<InstallReq>,
) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let done = modrinth::install(&app, &srv, &req.project).await?;
    Ok(Json(json!({ "installed": done })))
}

// ---------- red ----------

async fn network(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let public = net::public_ip(&app.http).await;
    let vpn: Vec<Value> = net::vpn_ips()
        .into_iter()
        .map(|(n, ip)| json!({ "name": n, "ip": ip.to_string() }))
        .collect();
    Ok(Json(json!({
        "port": srv.meta().port,
        "lan": net::lan_ips().iter().map(|i| i.to_string()).collect::<Vec<_>>(),
        "vpn": vpn,
        "public_ip": public,
        "upnp_mapped": srv.upnp_mapped.lock().unwrap().is_some(),
    })))
}

async fn upnp_now(State(app): State<AppState>, Path(id): Path<String>) -> R<Json<Value>> {
    let srv = get_srv(&app, &id)?;
    let port = srv.meta().port;
    let r = net::upnp_open(port).await?;
    *srv.upnp_mapped.lock().unwrap() = Some(port);
    let _ = srv.tx.send(Ev::Status);
    Ok(Json(serde_json::to_value(r)?))
}

// ---------- consola en vivo ----------

async fn events(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> R<Sse<impl Stream<Item = Result<Event, Infallible>>>> {
    let srv = get_srv(&app, &id)?;
    let rx = srv.tx.subscribe();
    let backlog = srv.backlog();
    let status_ev = |s: &Server| Event::default().event("status").data(s.info().to_string());
    let mut first = vec![status_ev(&srv), Event::default().event("clear").data("")];
    first.extend(backlog.into_iter().map(|l| Event::default().event("log").data(l)));
    let s2 = srv.clone();
    let live = BroadcastStream::new(rx).filter_map(move |r| {
        let s = s2.clone();
        async move {
            match r {
                Ok(Ev::Log(l)) => Some(Event::default().event("log").data(l)),
                Ok(Ev::Status) => Some(status_ev(&s)),
                Err(_) => None,
            }
        }
    });
    let all = stream::iter(first).chain(live).map(Ok);
    Ok(Sse::new(all).keep_alive(KeepAlive::default()))
}

// ---------- apagado ----------

async fn shutdown(app: AppState, max: Duration) {
    let servers: Vec<Arc<Server>> = app.servers.lock().unwrap().values().cloned().collect();
    let running: Vec<_> = servers
        .into_iter()
        .filter(|s| matches!(s.status(), Status::Running | Status::Starting | Status::Stopping))
        .collect();
    for s in &running {
        println!("Deteniendo «{}» (guardando el mundo)…", s.meta().name);
        let _ = runtime::stop(s).await;
    }
    for s in &running {
        if !s.wait_stopped(max).await {
            s.force_kill();
            s.wait_stopped(Duration::from_secs(5)).await;
        }
    }
    std::process::exit(0);
}

async fn quit(State(app): State<AppState>) -> Json<Value> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        shutdown(app, Duration::from_secs(90)).await;
    });
    Json(json!({ "ok": true }))
}

// ---------- arranque ----------

fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("JKHOSTMC_DATA") {
        return PathBuf::from(d);
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".into());
    let new = PathBuf::from(&home).join("JKHostMC");
    // Antes se llamaba CuboHost: se mueve la carpeta (servidores, Java, copias) al nombre nuevo.
    let old = PathBuf::from(&home).join("CuboHost");
    if !new.exists() && old.join("servers").is_dir() {
        if std::fs::rename(&old, &new).is_err() {
            return old;
        }
    }
    new
}

fn load_servers(data: &std::path::Path) -> HashMap<String, Arc<Server>> {
    let mut map = HashMap::new();
    let Ok(rd) = std::fs::read_dir(data.join("servers")) else {
        return map;
    };
    for e in rd.flatten() {
        let dir = e.path();
        let Ok(text) = std::fs::read_to_string(dir.join("cubohost.json")) else {
            continue;
        };
        match serde_json::from_str::<Meta>(&text) {
            Ok(mut meta) => {
                meta.id = e.file_name().to_string_lossy().to_string();
                // La descripción por defecto llevaba el nombre antiguo de la app.
                let pp = dir.join("server.properties");
                if let Some(motd) = props::read(&pp).get("motd").filter(|m| m.ends_with(" · CuboHost")) {
                    let mut ch = BTreeMap::new();
                    ch.insert("motd".to_string(), motd.replace(" · CuboHost", " · JKHostMC"));
                    let _ = props::update(&pp, &ch);
                }
                map.insert(meta.id.clone(), Server::new(dir, meta));
            }
            Err(err) => eprintln!("No se pudo leer {}: {err}", dir.display()),
        }
    }
    map
}

/// Abre un enlace externo (Modrinth, EULA, Playit…) en el navegador del sistema.
#[derive(Deserialize)]
struct UrlReq {
    url: String,
}

async fn open_url(Json(req): Json<UrlReq>) -> R<Json<Value>> {
    if !req.url.starts_with("https://") {
        bail!("Solo se abren enlaces https");
    }
    open::that_detached(&req.url)?;
    Ok(Json(json!({ "ok": true })))
}

fn router(app: AppState) -> Router {
    let api = Router::new()
        .route("/versions", get(versions))
        .route("/loader-versions", get(loader_versions))
        .route("/servers", get(list).post(create))
        .route("/servers/{id}", get(info).delete(delete).patch(update_meta))
        .route("/servers/{id}/start", post(start))
        .route("/servers/{id}/stop", post(stop))
        .route("/servers/{id}/kill", post(kill))
        .route("/servers/{id}/reinstall", post(reinstall))
        .route("/servers/{id}/command", post(command))
        .route("/servers/{id}/eula", post(eula))
        .route("/servers/{id}/events", get(events))
        .route("/servers/{id}/properties", get(get_props).put(put_props))
        .route(
            "/servers/{id}/files",
            get(list_files)
                .post(upload_file)
                .delete(delete_file)
                .layer(DefaultBodyLimit::max(1024 * 1024 * 1024)),
        )
        .route("/servers/{id}/open", post(open_folder))
        .route("/servers/{id}/network", get(network))
        .route("/servers/{id}/upnp", post(upnp_now))
        .route("/servers/{id}/modrinth", get(modrinth_search))
        .route("/servers/{id}/modrinth/install", post(modrinth_install))
        .route("/modpacks", get(modpack_search))
        .route("/servers/modpack", post(modpack_create))
        .route(
            "/servers/modpack/upload",
            post(modpack_upload).layer(axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024)),
        )
        .route("/servers/{id}/friends-pack", post(friends_pack))
        .route("/servers/{id}/mods/updates", get(mods_updates).post(mods_update))
        .route(
            "/servers/{id}/backups",
            get(backups_list).post(backups_create).delete(backups_delete),
        )
        .route("/servers/{id}/backups/restore", post(backups_restore))
        .route("/servers/{id}/players", get(players_get).post(players_post))
        .route("/servers/{id}/restart", post(restart_now).delete(restart_cancel))
        .route("/servers/{id}/logs", get(logs_list))
        .route("/servers/{id}/perf", get(perf_get))
        .route("/servers/{id}/perf/fix", post(perf_fix))
        .route("/servers/{id}/diagnosis", get(diagnosis_get).post(diagnosis_run))
        .route("/servers/{id}/packs/search", get(packs_search))
        .route("/servers/{id}/datapacks", get(datapacks_get).post(datapacks_post))
        .route("/servers/{id}/datapacks/upload", post(datapack_upload).layer(DefaultBodyLimit::max(512 * 1024 * 1024)))
        .route("/servers/{id}/resourcepack", get(resourcepack_get).post(resourcepack_post))
        .route("/servers/{id}/history", get(history_get))
        .route("/servers/{id}/history/summary", get(history_summary))
        .route("/servers/{id}/diagnosis/dismiss", post(diagnosis_dismiss))
        .route("/servers/{id}/mods/toggle", post(mods_toggle))
        .route("/servers/{id}/configs", get(configs_list))
        .route("/servers/{id}/configs/file", get(config_read).put(config_write).layer(DefaultBodyLimit::max(4 * 1024 * 1024)))
        .route("/servers/{id}/configs/restore", post(config_restore))
        .route("/settings", get(settings_get).put(settings_put))
        .route("/remote", get(remote_get).put(remote_put))
        .route("/remote/logout-all", post(remote_logout_all))
        .route("/servers/{id}/worlds", get(worlds_get).post(worlds_post))
        .route("/servers/{id}/worlds/upload", post(worlds_upload).layer(DefaultBodyLimit::disable()))
        .route("/servers/{id}/duplicate", post(duplicate))
        .route("/servers/{id}/gamerules", get(gamerules_get).post(gamerules_set))
        .route("/servers/{id}/stats", get(stats_get))
        .route("/servers/{id}/pregen", get(pregen_get).post(pregen_post))
        .route("/servers/{id}/upgrade/check", post(upgrade_check))
        .route("/servers/{id}/upgrade", post(upgrade_apply))
        .route("/tunnel", get(tunnel_get).put(tunnel_cfg))
        .route("/tunnel/start", post(tunnel_start))
        .route("/tunnel/stop", post(tunnel_stop))
        .route("/servers/{id}/perf/tps", post(perf_tps))
        .route("/servers/{id}/logs/file", get(logs_read))
        .route("/servers/{id}/alerts", post(alerts_seen))
        .route("/servers/{id}/backups/open", post(backups_open))
        .route("/open-url", post(open_url))
        .route("/quit", post(quit));

    Router::new()
        .route("/", get(|| async { Html(INDEX) }))
        .route(
            "/fonts/pixelify.ttf",
            get(|| async {
                (
                    [
                        (axum::http::header::CONTENT_TYPE, "font/ttf"),
                        (axum::http::header::CACHE_CONTROL, "max-age=31536000"),
                    ],
                    FONT,
                )
            }),
        )
        .nest("/api", api)
        .with_state(app)
}

/// Para pruebas: JKHOSTMC_MONITOR=N abre la ventana centrada en el monitor N.
fn show_main(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Icono de la bandeja: clic para abrir, menú para abrir o cerrar del todo.
fn build_tray(handle: &mut tauri::App, app: AppState) -> tauri::Result<()> {
    use tauri::Manager;
    use tauri::{
        menu::{Menu, MenuItem},
        tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    };
    let open_i = MenuItem::with_id(handle, "open", "Abrir JKHostMC", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(handle, "quit", "Cerrar JKHostMC y sus servidores", true, None::<&str>)?;
    let menu = Menu::with_items(handle, &[&open_i, &quit_i])?;
    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("JKHostMC")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |h, ev| match ev.id.as_ref() {
            "open" => show_main(h),
            "quit" => {
                if let Some(w) = h.get_webview_window("main") {
                    let _ = w.eval("window.cuboClosing && window.cuboClosing()");
                }
                tauri::async_runtime::spawn(shutdown(app.clone(), Duration::from_secs(90)));
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = handle.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(handle)?;
    Ok(())
}

fn place_on_monitor(win: &tauri::WebviewWindow) {
    let Some(n) = std::env::var("JKHOSTMC_MONITOR")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    else {
        return;
    };
    let Ok(monitors) = win.available_monitors() else { return };
    let Some(m) = monitors.get(n) else { return };
    let (pos, size) = (m.position(), m.size());
    let Ok(outer) = win.outer_size() else { return };
    let x = pos.x + (size.width as i32 - outer.width as i32).max(0) / 2;
    let y = pos.y + (size.height as i32 - outer.height as i32).max(0) / 2;
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
}

fn main() {
    use tauri::Manager;

    let data = data_dir();
    std::fs::create_dir_all(data.join("servers")).expect("no se pudo crear la carpeta de datos");
    let http = reqwest::Client::builder()
        .user_agent(concat!("JKHostMC/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let app: AppState = Arc::new(App {
        servers: StdMutex::new(load_servers(&data)),
        settings: StdMutex::new(settings::load(&data)),
        tunnel: Default::default(),
        remote: Default::default(),
        data,
        http,
        cache: util::Cache::new(),
        java_lock: tokio::sync::Mutex::new(()),
    });

    // El panel interno solo escucha en este PC: nadie de fuera puede manejarlo.
    let listener = (8765..8800)
        .find_map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).ok())
        .expect("no hay puertos libres para el panel");
    listener.set_nonblocking(true).unwrap();
    let url: tauri::Url = format!("http://{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let routes = router(app.clone());
    let sched = app.clone();
    let sched_restart = app.clone();
    let sched_perf = app.clone();
    let boot = app.clone();
    let tray_app = app.clone();
    let remote_boot = app.clone();
    let minimized = std::env::args().any(|a| a == "--minimized");
    let on_close = app.clone();

    tauri::Builder::default()
        // Una sola JKHostMC a la vez: si ya está abierta, se trae al frente.
        .plugin(tauri_plugin_single_instance::init(|handle, _, _| {
            if let Some(w) = handle.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .setup(move |handle| {
            tauri::async_runtime::spawn(backup::scheduler(sched));
            tauri::async_runtime::spawn(restart::scheduler(sched_restart));
            tauri::async_runtime::spawn(perf::sampler(sched_perf));
            // Servidores marcados para encenderse al abrir JKHostMC.
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if boot.settings.lock().unwrap().tunnel_autostart {
                    let _ = tunnel::start(&boot).await;
                }
                let list: Vec<Arc<Server>> = boot.servers.lock().unwrap().values().cloned().collect();
                for s in list {
                    let m = s.meta();
                    if m.autostart && m.installed && s.status() == Status::Stopped {
                        s.log("[JKHostMC] Encendido automático al abrir JKHostMC.");
                        if let Err(e) = runtime::start(&boot, &s).await {
                            s.set_error(Some(format!("No se pudo encender al abrir JKHostMC: {e:#}")));
                        }
                    }
                }
            });
            build_tray(handle, tray_app)?;
            let remote_app = remote_boot.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(e) = remote::apply(&remote_app, router(remote_app.clone())).await {
                    eprintln!("acceso desde el móvil: {e:#}");
                }
            });
            tauri::async_runtime::spawn(async move {
                let l = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(l, routes).await.unwrap();
            });
            let win = tauri::WebviewWindowBuilder::new(
                handle,
                "main",
                tauri::WebviewUrl::External(url.clone()),
            )
            .title("JKHostMC")
            .inner_size(1280.0, 820.0)
            .min_inner_size(900.0, 600.0)
            .center()
            .disable_drag_drop_handler()
            .visible(!minimized)
            .build()?;
            place_on_monitor(&win);
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if on_close.settings.lock().unwrap().close_to_tray {
                    // Sigue funcionando en la bandeja del sistema.
                    api.prevent_close();
                    let _ = window.hide();
                    return;
                }
                let busy = on_close.servers.lock().unwrap().values().any(|s| {
                    matches!(
                        s.status(),
                        Status::Running | Status::Starting | Status::Stopping
                    )
                });
                if busy {
                    // Primero se guardan los mundos; la app se cierra sola al terminar.
                    api.prevent_close();
                    if let Some(w) = window.app_handle().get_webview_window("main") {
                        let _ = w.eval("window.cuboClosing && window.cuboClosing()");
                    }
                    let a = on_close.clone();
                    tauri::async_runtime::spawn(shutdown(a, Duration::from_secs(90)));
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("no se pudo iniciar JKHostMC");
}
