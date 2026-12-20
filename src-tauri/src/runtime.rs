//! Estado de cada servidor: proceso de Java, consola, jugadores conectados.

use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::Duration,
};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    sync::{broadcast, oneshot, watch, Mutex},
};

use crate::{backup, java, net, util, AppState};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Meta {
    pub id: String,
    pub name: String,
    pub mc: String,
    pub loader: String,
    #[serde(default)]
    pub loader_version: Option<String>,
    pub ram_mb: u32,
    pub java: u32,
    pub port: u16,
    /// Argumentos para Java (sin la memoria), calculados al instalar.
    #[serde(default)]
    pub launch: Option<Vec<String>>,
    #[serde(default)]
    pub installed: bool,
    /// Abrir el puerto en el router (UPnP) al iniciar.
    #[serde(default)]
    pub upnp: bool,
    /// Volver a arrancar solo si se cae.
    #[serde(default = "yes")]
    pub auto_restart: bool,
    /// Encender al abrir JKHostMC.
    #[serde(default)]
    pub autostart: bool,
    /// Copias de seguridad automáticas del mundo.
    #[serde(default)]
    pub backup: BackupCfg,
    /// Reinicios programados.
    #[serde(default)]
    pub restart: crate::restart::RestartCfg,
    /// Nombre real de cada regla del juego en esta versión (se descubre al consultarlas).
    #[serde(default)]
    pub gamerule_names: std::collections::BTreeMap<String, String>,
    /// Reglas cambiadas con el servidor apagado, para aplicar al encender.
    #[serde(default)]
    pub pending_gamerules: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BackupCfg {
    pub enabled: bool,
    /// Cada cuántas horas, mientras el servidor está encendido.
    pub hours: u32,
    /// Cuántas copias automáticas se guardan antes de borrar las más viejas.
    pub keep: u32,
}

impl Default for BackupCfg {
    fn default() -> Self {
        BackupCfg { enabled: true, hours: 2, keep: 10 }
    }
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Stopped,
    Installing,
    Starting,
    Running,
    Stopping,
}

#[derive(Clone)]
pub enum Ev {
    Log(String),
    Status,
}

pub struct Server {
    pub dir: PathBuf,
    pub meta: StdMutex<Meta>,
    pub status: watch::Sender<Status>,
    pub tx: broadcast::Sender<Ev>,
    pub players: StdMutex<BTreeSet<String>>,
    pub error: StdMutex<Option<String>>,
    pub upnp_mapped: StdMutex<Option<u16>>,
    logs: StdMutex<VecDeque<String>>,
    stdin: Mutex<Option<ChildStdin>>,
    kill: StdMutex<Option<oneshot::Sender<()>>>,
    run: AtomicU64,
    /// Hay una copia en curso.
    pub backing: AtomicBool,
    /// El servidor llegó a estar en línea en esta sesión (para copiar al detener).
    pub ran: AtomicBool,
    pub last_backup: StdMutex<Option<std::time::Instant>>,
    pub restart_plan: StdMutex<Option<crate::restart::Plan>>,
    /// Hora programada que el usuario canceló (no se vuelve a lanzar).
    pub restart_skip: StdMutex<Option<chrono::DateTime<chrono::Local>>>,
    pub restarting: AtomicBool,
    /// Caídas recientes, para no quedarse en bucle reiniciando.
    pub crashes: StdMutex<Vec<std::time::Instant>>,
    /// PID del proceso de Java en marcha (0 si no hay).
    pub pid: std::sync::atomic::AtomicU32,
    pub perf: StdMutex<crate::perf::PerfState>,
}

impl Server {
    pub fn new(dir: PathBuf, meta: Meta) -> Arc<Self> {
        Arc::new(Server {
            dir,
            meta: StdMutex::new(meta),
            status: watch::Sender::new(Status::Stopped),
            tx: broadcast::channel(1024).0,
            players: Default::default(),
            error: Default::default(),
            upnp_mapped: Default::default(),
            logs: Default::default(),
            stdin: Mutex::new(None),
            kill: Default::default(),
            run: AtomicU64::new(0),
            backing: AtomicBool::new(false),
            ran: AtomicBool::new(false),
            last_backup: Default::default(),
            restart_plan: Default::default(),
            restart_skip: Default::default(),
            restarting: AtomicBool::new(false),
            crashes: Default::default(),
            pid: Default::default(),
            perf: Default::default(),
        })
    }

    pub fn meta(&self) -> Meta {
        self.meta.lock().unwrap().clone()
    }

    pub fn save(&self) -> Result<()> {
        let json = serde_json::to_string_pretty(&self.meta())?;
        std::fs::write(self.dir.join("cubohost.json"), json)?;
        Ok(())
    }

    pub fn status(&self) -> Status {
        *self.status.borrow()
    }

    pub fn set_status(&self, s: Status) {
        self.status.send_replace(s);
        let _ = self.tx.send(Ev::Status);
    }

    pub fn set_error(&self, e: Option<String>) {
        if let Some(msg) = &e {
            self.alert(msg);
        }
        *self.error.lock().unwrap() = e;
        let _ = self.tx.send(Ev::Status);
    }

    /// Deja anotado un problema importante para que el usuario lo vea aunque no estuviera mirando.
    pub fn alert(&self, msg: impl AsRef<str>) {
        crate::logs::push_alert(&self.dir, msg.as_ref());
        crate::logs::append(&self.dir, &format!("[AVISO] {}", msg.as_ref()));
        let _ = self.tx.send(Ev::Status);
    }
    pub fn log(&self, line: impl AsRef<str>) {
        let line = util::strip_ansi(line.as_ref());
        if line.starts_with("[JKHostMC]") || line.starts_with("> ") {
            crate::logs::append(&self.dir, &line);
        }
        {
            let mut l = self.logs.lock().unwrap();
            if l.len() >= 3000 {
                l.pop_front();
            }
            l.push_back(line.clone());
        }
        let _ = self.tx.send(Ev::Log(line));
    }

    pub fn backlog(&self) -> Vec<String> {
        self.logs.lock().unwrap().iter().cloned().collect()
    }

    pub fn eula_ok(&self) -> bool {
        std::fs::read_to_string(self.dir.join("eula.txt"))
            .map(|t| {
                t.lines()
                    .any(|l| l.trim().eq_ignore_ascii_case("eula=true"))
            })
            .unwrap_or(false)
    }

    pub fn info(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self.meta()).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("launch");
        o.insert("status".into(), serde_json::to_value(self.status()).unwrap());
        o.insert(
            "players".into(),
            serde_json::to_value(&*self.players.lock().unwrap()).unwrap(),
        );
        o.insert(
            "error".into(),
            serde_json::to_value(&*self.error.lock().unwrap()).unwrap(),
        );
        o.insert("eula".into(), self.eula_ok().into());
        o.insert("backing_up".into(), self.backing.load(Ordering::SeqCst).into());
        crate::restart::info(self, o);
        o.insert("alerts_unseen".into(), crate::logs::unseen(&self.dir).into());
        o.insert(
            "upnp_mapped".into(),
            self.upnp_mapped.lock().unwrap().is_some().into(),
        );
        v
    }

    /// Interpreta líneas de la consola: arranque completo y jugadores.
    fn handle_line(&self, line: &str) {
        if line.contains("Can't keep up!") {
            self.perf.lock().unwrap().note_lag(line);
        }
        if line.contains("Done (") && line.contains("help") && self.status() == Status::Starting {
            self.ran.store(true, Ordering::SeqCst);
            *self.last_backup.lock().unwrap() = Some(std::time::Instant::now());
            self.set_status(Status::Running);
            self.log("[JKHostMC] ¡Servidor listo! Tus amigos ya pueden entrar.");
            return;
        }
        let msg = line.rsplit("]: ").next().unwrap_or(line);
        for (suffix, joined) in [(" joined the game", true), (" left the game", false)] {
            if let Some(name) = msg.strip_suffix(suffix) {
                if !name.contains(' ') && !name.is_empty() {
                    let mut p = self.players.lock().unwrap();
                    if joined {
                        p.insert(name.to_string());
                    } else {
                        p.remove(name);
                    }
                    drop(p);
                    let _ = self.tx.send(Ev::Status);
                }
            }
        }
    }

/// Manda un comando y recoge lo que responde el servidor durante `wait`.
    pub async fn command_capture(&self, cmd: &str, wait: Duration) -> Result<Vec<String>> {
        let mut rx = self.tx.subscribe();
        self.log(format!("> {cmd}"));
        self.send(cmd).await?;
        let mut out = vec![];
        let _ = tokio::time::timeout(wait, async {
            loop {
                match rx.recv().await {
                    Ok(Ev::Log(l)) if !l.starts_with("> ") && !l.starts_with("[JKHostMC]") => {
                        out.push(l);
                        if out.len() > 40 {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        })
        .await;
        Ok(out)
    }
    pub async fn send(&self, cmd: &str) -> Result<()> {
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            bail!("El servidor no está en marcha");
        };
        stdin.write_all(format!("{cmd}\n").as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub fn force_kill(&self) {
        if let Some(k) = self.kill.lock().unwrap().take() {
            let _ = k.send(());
        }
    }

    pub async fn wait_stopped(&self, max: Duration) -> bool {
        let mut rx = self.status.subscribe();
        let ok = tokio::time::timeout(max, rx.wait_for(|s| *s == Status::Stopped))
            .await
            .is_ok();
        ok
    }
}

/// Lee la salida de un proceso línea a línea y la manda a la consola.
pub fn pipe<R: AsyncRead + Unpin + Send + 'static>(srv: Arc<Server>, r: R) {
    tokio::spawn(async move {
        let mut rd = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                    srv.log(&line);
                    srv.handle_line(&line);
                }
            }
        }
    });
}

pub fn command(program: &std::path::Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

pub async fn start(app: &AppState, srv: &Arc<Server>) -> Result<()> {
    if srv.status() != Status::Stopped {
        bail!("El servidor ya está en marcha");
    }
    let meta = srv.meta();
    let launch = match (&meta.launch, meta.installed) {
        (Some(l), true) => l.clone(),
        _ => bail!("El servidor no está instalado. Pulsa «Reinstalar»."),
    };
    if !srv.eula_ok() {
        bail!("Antes de iniciar tienes que aceptar el EULA de Minecraft");
    }
    srv.set_error(None);
    srv.players.lock().unwrap().clear();
    srv.set_status(Status::Starting);
    let java = match java::ensure(app, meta.java, &|m| srv.log(m)).await {
        Ok(j) => j,
        Err(e) => {
            srv.set_status(Status::Stopped);
            return Err(e);
        }
    };
    let mut args = vec![
        format!("-Xms{}M", meta.ram_mb.min(1024)),
        format!("-Xmx{}M", meta.ram_mb),
    ];
    args.extend(launch);
    srv.log(format!("[JKHostMC] Iniciando: java {}", args.join(" ")));

    let mut cmd = command(&java);
    cmd.args(&args).current_dir(&srv.dir);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            srv.set_status(Status::Stopped);
            bail!("No se pudo iniciar Java: {e}");
        }
    };
    util::job::adopt(&child);
    srv.pid.store(child.id().unwrap_or(0), Ordering::SeqCst);
    pipe(srv.clone(), child.stdout.take().unwrap());
    pipe(srv.clone(), child.stderr.take().unwrap());
    *srv.stdin.lock().await = child.stdin.take();
    let started_at = std::time::SystemTime::now();
    let (ktx, krx) = oneshot::channel::<()>();
    *srv.kill.lock().unwrap() = Some(ktx);
    srv.run.fetch_add(1, Ordering::SeqCst);

    if meta.upnp {
        let s = srv.clone();
        tokio::spawn(async move { net::upnp_for_server(&s).await });
    }

    srv.ran.store(false, Ordering::SeqCst);
    let s = srv.clone();
    let app2 = app.clone();
    tokio::spawn(async move {
        let code = tokio::select! {
            r = child.wait() => r.ok(),
            _ = krx => {
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        };
        *s.stdin.lock().await = None;
        s.kill.lock().unwrap().take();
        s.players.lock().unwrap().clear();
        let mapped = s.upnp_mapped.lock().unwrap().take();
        if let Some(p) = mapped {
            tokio::spawn(net::upnp_close(p));
        }
        let code = code.and_then(|c| c.code());
        s.pid.store(0, Ordering::SeqCst);
        let mut crashed = false;
        let mut diagnosis = None;
        if s.status() == Status::Starting && code != Some(0) {
            let s3 = s.clone();
            diagnosis = tokio::task::spawn_blocking(move || crate::diagnose::run(&s3, None, Some(started_at))).await.ok().flatten();
            let msg = match &diagnosis {
                Some(d) => format!("No arrancó: {}", d.summary()),
                None => "El servidor se cerró mientras arrancaba. Revisa la consola.".into(),
            };
            s.set_error(Some(msg));
        } else if s.status() == Status::Running {
            // Nadie pidió detenerlo: o se cayó, o alguien escribió /stop dentro del juego.
            let crash = recent_crash_report(&s.dir);
            if crash || code != Some(0) {
                crashed = true;
                let s3 = s.clone();
                diagnosis = tokio::task::spawn_blocking(move || crate::diagnose::run(&s3, None, Some(started_at))).await.ok().flatten();
                s.set_error(Some(match &diagnosis {
                    Some(d) => format!("Se cayó: {} Mira la pestaña Registros.", d.summary()),
                    None => format!(
                        "El servidor se cerró de golpe (código {}).{}",
                        code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                        if crash { " Hay un informe de cierre en la pestaña Registros." } else { " Revisa la pestaña Registros." }
                    ),
                }));
            }
        }
        s.log(format!(
            "[JKHostMC] Servidor detenido (código {}).",
            code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        ));
        // Con el mundo ya guardado y cerrado, se hace una copia antes de marcarlo como detenido.
        if s.ran.swap(false, Ordering::SeqCst) && s.meta().backup.enabled && backup::has_world(&s) {
            s.set_status(Status::Stopping);
            if let Err(e) = backup::create(&app2, &s, "al-detener").await {
                s.log(format!("[JKHostMC] No se pudo hacer la copia: {e:#}"));
                s.alert(format!("No se pudo hacer la copia de seguridad al detener: {e:#}"));
            }
        }
        s.set_status(Status::Stopped);
        let pointless = diagnosis.as_ref().is_some_and(|d| d.retry_useless());
        if crashed && pointless && s.meta().auto_restart {
            s.log("[JKHostMC] No se vuelve a arrancar solo: fallaría igual hasta que se arregle el problema.");
        }
        if crashed && !pointless && s.meta().auto_restart {
            let recent = {
                let mut c = s.crashes.lock().unwrap();
                c.retain(|t| t.elapsed() < Duration::from_secs(600));
                c.push(std::time::Instant::now());
                c.len()
            };
            if recent > 3 {
                s.alert("Se ha caído más de 3 veces en 10 minutos; no se vuelve a arrancar solo. Revisa el informe de cierre (suele ser un mod que falla).");
            } else {
                s.log(format!("[JKHostMC] Se volverá a arrancar en 10 segundos (intento {recent} de 3)…"));
                let (a, s2) = (app2.clone(), s.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    if s2.status() == Status::Stopped && s2.meta().auto_restart {
                        if let Err(e) = start_boxed(a, s2.clone()).await {
                            s2.set_error(Some(format!("No se pudo volver a arrancar tras la caída: {e:#}")));
                        }
                    }
                });
            }
        }
    });
    tokio::spawn(crate::gamerules::after_start(srv.clone()));
    Ok(())
}

/// ¿Minecraft acaba de escribir un informe de cierre (crash report)?
fn recent_crash_report(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir.join("crash-reports"))
        .map(|rd| {
            rd.flatten().any(|e| {
                e.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age < Duration::from_secs(180))
            })
        })
        .unwrap_or(false)
}

pub async fn stop(srv: &Arc<Server>) -> Result<()> {
    match srv.status() {
        Status::Running | Status::Starting => {}
        Status::Stopping => return Ok(()),
        _ => bail!("El servidor no está en marcha"),
    }
    srv.set_status(Status::Stopping);
    srv.log("[JKHostMC] Guardando el mundo y deteniendo…");
    if srv.send("stop").await.is_err() {
        srv.force_kill();
    }
    let run = srv.run.load(Ordering::SeqCst);
    let s = srv.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(90)).await;
        if s.status() == Status::Stopping && s.run.load(Ordering::SeqCst) == run {
            s.log("[JKHostMC] No respondió en 90 s; se fuerza el cierre.");
            s.force_kill();
        }
    });
    Ok(())
}

/// `start` en una caja, para poder llamarlo desde dentro de su propia tarea (rearranque tras caída).
pub fn start_boxed(
    app: AppState,
    srv: Arc<Server>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
    Box::pin(async move { start(&app, &srv).await })
}
