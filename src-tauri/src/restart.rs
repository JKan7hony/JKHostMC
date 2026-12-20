//! Reinicios programados: a horas fijas, con cuenta atrás en el chat del juego.

use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use anyhow::{bail, Result};
use chrono::{DateTime, Local, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    runtime::{self, Ev, Server, Status},
    AppState,
};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RestartCfg {
    pub enabled: bool,
    /// Horas del día, "HH:MM".
    pub times: Vec<String>,
    /// Minutos de aviso en el chat antes de reiniciar (0 = sin aviso).
    pub warn_minutes: u32,
}

impl Default for RestartCfg {
    fn default() -> Self {
        RestartCfg { enabled: false, times: vec!["05:00".into()], warn_minutes: 5 }
    }
}

/// Un reinicio ya decidido, con su cuenta atrás.
pub struct Plan {
    pub at: DateTime<Local>,
    pub manual: bool,
    /// Avisos ya enviados (segundos antes del reinicio).
    pub sent: Vec<i64>,
}

/// Momentos de aviso, en segundos antes del reinicio.
const WARNINGS: [i64; 9] = [15 * 60, 10 * 60, 5 * 60, 3 * 60, 2 * 60, 60, 30, 10, 5];

pub fn parse_time(t: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(t.trim(), "%H:%M").ok()
}

/// Limpia y ordena las horas; descarta las que no son válidas.
pub fn normalize(cfg: &mut RestartCfg) {
    let mut v: Vec<NaiveTime> = cfg.times.iter().filter_map(|t| parse_time(t)).collect();
    v.sort();
    v.dedup();
    v.truncate(12);
    cfg.times = v.iter().map(|t| t.format("%H:%M").to_string()).collect();
    cfg.warn_minutes = cfg.warn_minutes.min(15);
    if cfg.times.is_empty() {
        cfg.enabled = false;
    }
}

/// Siguiente hora programada estrictamente posterior a `now`.
pub fn next_time(cfg: &RestartCfg, now: DateTime<Local>) -> Option<DateTime<Local>> {
    let mut best: Option<DateTime<Local>> = None;
    for t in cfg.times.iter().filter_map(|t| parse_time(t)) {
        for day in 0..2 {
            let date = now.date_naive() + chrono::Days::new(day);
            let Some(at) = Local.from_local_datetime(&date.and_time(t)).earliest() else { continue };
            if at > now {
                best = Some(best.map_or(at, |b| b.min(at)));
                break;
            }
        }
    }
    best
}

fn human(secs: i64) -> String {
    match secs {
        s if s >= 120 => format!("{} minutos", (s + 30) / 60),
        s if s >= 60 => "1 minuto".into(),
        1 => "1 segundo".into(),
        s => format!("{s} segundos"),
    }
}

/// Mensaje de color en el chat. Todo en ASCII con escapes \u, que entienden tanto el
/// JSON de versiones antiguas como el SNBT de las nuevas, sin líos de codificación.
async fn announce(srv: &Server, text: &str, color: &str) {
    let mut esc = String::new();
    for c in format!("[Reinicio] {text}").chars() {
        match c {
            '"' => esc.push_str("\\\""),
            '\\' => esc.push_str("\\\\"),
            c if c.is_ascii() && !c.is_control() => esc.push(c),
            c => esc.push_str(&format!("\\u{:04x}", c as u32)),
        }
    }
    let _ = srv
        .send(&format!(r#"tellraw @a {{"text":"{esc}","color":"{color}"}}"#))
        .await;
}

pub fn info(srv: &Server, o: &mut serde_json::Map<String, Value>) {
    let cfg = srv.meta().restart;
    let plan = srv.restart_plan.lock().unwrap();
    let next = match &*plan {
        Some(p) => Some(p.at),
        None if cfg.enabled && srv.status() == Status::Running => next_time(&cfg, Local::now()),
        None => None,
    };
    o.insert("next_restart".into(), next.map(|t| t.timestamp_millis()).into());
    o.insert("restart_countdown".into(), plan.is_some().into());
    o.insert("restarting".into(), srv.restarting.load(Ordering::SeqCst).into());
}

/// Reinicio inmediato o con cuenta atrás (en segundos).
pub fn request(srv: &Arc<Server>, countdown: i64) -> Result<()> {
    if srv.status() != Status::Running {
        bail!("El servidor no está en línea");
    }
    if srv.restarting.load(Ordering::SeqCst) {
        bail!("Ya se está reiniciando");
    }
    *srv.restart_plan.lock().unwrap() = Some(Plan {
        at: Local::now() + chrono::Duration::seconds(countdown.clamp(0, 900)),
        manual: true,
        sent: vec![],
    });
    let _ = srv.tx.send(Ev::Status);
    Ok(())
}

pub async fn cancel(srv: &Arc<Server>) -> Result<()> {
    let plan = srv.restart_plan.lock().unwrap().take();
    let Some(plan) = plan else { bail!("No hay ningún reinicio en marcha") };
    if !plan.manual {
        *srv.restart_skip.lock().unwrap() = Some(plan.at);
    }
    if !plan.sent.is_empty() {
        announce(srv, "Reinicio cancelado.", "green").await;
    }
    srv.log("[JKHostMC] Reinicio cancelado.");
    let _ = srv.tx.send(Ev::Status);
    Ok(())
}

async fn do_restart(app: AppState, srv: Arc<Server>) {
    if srv.restarting.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = srv.tx.send(Ev::Status);
    srv.log("[JKHostMC] Reiniciando el servidor…");
    if runtime::stop(&srv).await.is_ok() && !srv.wait_stopped(Duration::from_secs(300)).await {
        srv.force_kill();
        srv.wait_stopped(Duration::from_secs(10)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    if srv.status() == Status::Stopped {
        if let Err(e) = runtime::start(&app, &srv).await {
            srv.log(format!("[JKHostMC] No se pudo volver a arrancar: {e:#}"));
            srv.set_error(Some(format!("El reinicio falló al arrancar: {e:#}")));
        }
    }
    srv.restarting.store(false, Ordering::SeqCst);
    let _ = srv.tx.send(Ev::Status);
}

/// Revisa cada segundo los horarios y las cuentas atrás.
pub async fn scheduler(app: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let servers: Vec<Arc<Server>> = app.servers.lock().unwrap().values().cloned().collect();
        for srv in servers {
            tick(&app, &srv).await;
        }
    }
}

async fn tick(app: &AppState, srv: &Arc<Server>) {
    let now = Local::now();
    let cfg = srv.meta().restart;
    if srv.status() != Status::Running || srv.restarting.load(Ordering::SeqCst) {
        if srv.restart_plan.lock().unwrap().take().is_some() {
            let _ = srv.tx.send(Ev::Status);
        }
        return;
    }

    // ¿Toca empezar una cuenta atrás programada?
    let has_plan = srv.restart_plan.lock().unwrap().is_some();
    if !has_plan {
        if !cfg.enabled {
            return;
        }
        let Some(next) = next_time(&cfg, now) else { return };
        if *srv.restart_skip.lock().unwrap() == Some(next) {
            return;
        }
        let window = (cfg.warn_minutes as i64 * 60).max(1);
        if (next - now).num_seconds() >= window {
            return;
        }
        *srv.restart_plan.lock().unwrap() = Some(Plan { at: next, manual: false, sent: vec![] });
        let _ = srv.tx.send(Ev::Status);
    } else if !cfg.enabled && !srv.restart_plan.lock().unwrap().as_ref().unwrap().manual {
        // Se desactivaron los reinicios durante la cuenta atrás.
        let _ = cancel(srv).await;
        return;
    }

    // Avisos y reinicio.
    let (fire, warn) = {
        let mut guard = srv.restart_plan.lock().unwrap();
        let plan = guard.as_mut().unwrap();
        let left = (plan.at - now).num_milliseconds().max(0);
        let left_s = (left + 999) / 1000;
        if left == 0 {
            guard.take();
            (true, None)
        } else {
            let limit = if plan.manual { 15 * 60 } else { cfg.warn_minutes as i64 * 60 };
            // El primer aviso dice el tiempo real; luego, los de la lista.
            let due: Vec<i64> = WARNINGS
                .iter()
                .copied()
                .filter(|w| *w <= limit && left_s <= *w && !plan.sent.contains(w))
                .collect();
            if due.is_empty() {
                (false, None)
            } else {
                plan.sent.extend(due);
                (false, Some(left_s))
            }
        }
    };
    if let Some(s) = warn {
        announce(srv, &format!("El servidor se reiniciará en {}.", human(s)), "gold").await;
        srv.log(format!("[JKHostMC] Aviso: reinicio en {}.", human(s)));
    }
    if fire {
        announce(srv, "Reiniciando ahora. Vuelve a entrar en un minuto.", "red").await;
        tokio::spawn(do_restart(app.clone(), srv.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u32, m: u32) -> DateTime<Local> {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 6, 10).unwrap();
        Local.from_local_datetime(&d.and_hms_opt(h, m, 0).unwrap()).unwrap()
    }

    #[test]
    fn siguiente_hora() {
        let cfg = RestartCfg { enabled: true, times: vec!["05:00".into(), "17:30".into()], warn_minutes: 5 };
        assert_eq!(next_time(&cfg, at(4, 0)), Some(at(5, 0)));
        assert_eq!(next_time(&cfg, at(5, 0)), Some(at(17, 30)));
        assert_eq!(next_time(&cfg, at(18, 0)).unwrap().format("%d %H:%M").to_string(), "11 05:00");
    }

    #[test]
    fn limpia_horas() {
        let mut cfg = RestartCfg { enabled: true, times: vec!["17:30".into(), "nope".into(), "5:00".into(), "05:00".into()], warn_minutes: 99 };
        normalize(&mut cfg);
        assert_eq!(cfg.times, vec!["05:00", "17:30"]);
        assert_eq!(cfg.warn_minutes, 15);
    }

    #[test]
    fn textos() {
        assert_eq!(human(300), "5 minutos");
        assert_eq!(human(60), "1 minuto");
        assert_eq!(human(10), "10 segundos");
    }
}
