//! Rendimiento: RAM y CPU del proceso de Java, y medida del lag (TPS) a petición.

use std::{
    collections::VecDeque,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::{
    runtime::{Server, Status},
    AppState,
};

/// 10 minutos de muestras, una cada 2 segundos.
const KEEP: usize = 300;

#[derive(Default)]
pub struct PerfState {
    last: Option<(u32, u64, Instant)>,
    /// [hora en ms, % de CPU del equipo, MB de RAM]
    samples: VecDeque<[f64; 3]>,
    /// Avisos de "Can't keep up!" de la consola: (cuándo, ms de retraso).
    lag: VecDeque<(Instant, u64)>,
    /// Muestras seguidas con la memoria del PC casi llena.
    pc_mem_high: u32,
    /// Último aviso de cada tipo (para no repetirlo cada minuto).
    alerted: std::collections::HashMap<&'static str, Instant>,
    /// Problema detectado más reciente: (tipo, hora en ms, texto).
    advice: Option<(&'static str, i64, String)>,
}

impl PerfState {
    /// Línea "Can't keep up! Is the server overloaded? Running 2034ms or 40 ticks behind".
    pub fn note_lag(&mut self, line: &str) {
        let ms = line.split("Running ").nth(1).and_then(|r| r.split("ms").next()).and_then(|n| n.trim().parse().ok()).unwrap_or(0);
        self.lag.push_back((Instant::now(), ms));
        while self.lag.len() > 50 {
            self.lag.pop_front();
        }
    }
}

/// % de memoria del PC en uso y total en MB.
#[cfg(windows)]
pub fn pc_memory() -> Option<(u32, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut m) == 0 {
            return None;
        }
        Some((m.dwMemoryLoad, m.ullTotalPhys / 1_048_576))
    }
}

#[cfg(not(windows))]
pub fn pc_memory() -> Option<(u32, u64)> {
    None
}

/// Busca problemas sostenidos y avisa (como mucho una vez por hora y tipo).
fn check(srv: &Server, st: &mut PerfState) {
    let mut found: Vec<(&'static str, String)> = vec![];
    st.lag.retain(|(t, _)| t.elapsed() < Duration::from_secs(600));
    if st.lag.len() >= 3 {
        let worst = st.lag.iter().map(|x| x.1).max().unwrap_or(0);
        found.push(("lag", format!("El servidor va con lag: se ha retrasado {} veces en los últimos 10 minutos (hasta {:.1} s).", st.lag.len(), worst as f64 / 1000.0)));
    }
    if st.samples.len() >= 150 {
        let recent: Vec<f64> = st.samples.iter().rev().take(150).map(|x| x[1]).collect();
        let avg = recent.iter().sum::<f64>() / recent.len() as f64;
        if avg >= 85.0 {
            found.push(("cpu", format!("El servidor lleva 5 minutos usando casi todo el procesador del PC ({avg:.0} % de media).")));
        }
    }
    if let Some((load, _)) = pc_memory() {
        st.pc_mem_high = if load >= 92 { st.pc_mem_high + 1 } else { 0 };
        if st.pc_mem_high >= 15 {
            found.push(("pc_memory", format!("Tu PC se está quedando sin memoria ({load} % en uso). El servidor puede ir a tirones o cerrarse.")));
        }
    }
    for (kind, msg) in found {
        if st.alerted.get(kind).is_some_and(|t| t.elapsed() < Duration::from_secs(3600)) {
            continue;
        }
        st.alerted.insert(kind, Instant::now());
        st.advice = Some((kind, chrono::Local::now().timestamp_millis(), msg.clone()));
        srv.log(format!("[JKHostMC] {msg}"));
        srv.alert(&msg);
    }
}

/// Consejos para el último problema (si es de la última media hora).
pub fn advice(srv: &Server) -> Option<Value> {
    let (kind, time, msg) = srv.perf.lock().unwrap().advice.clone()?;
    if chrono::Local::now().timestamp_millis() - time > 30 * 60 * 1000 {
        return None;
    }
    let m = srv.meta();
    let props = crate::props::read(&srv.dir.join("server.properties"));
    let num = |k: &str, d: u32| props.get(k).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(d);
    let (view, sim) = (num("view-distance", 10), num("simulation-distance", 10));
    let mut tips: Vec<Value> = vec![];
    if kind != "pc_memory" && (view > 8 || sim > 6) {
        tips.push(json!({ "text": format!("Bajar la distancia de visión a 8 y la de simulación a 6 (ahora {view} y {sim}). Se nota poco al jugar y alivia mucho.", ), "action": "view_distance" }));
    }
    if kind == "lag" && m.loader != "vanilla" {
        let done = crate::pregen::status(srv)["progress"]["done"].as_bool().unwrap_or(false);
        if !done {
            tips.push(json!({ "text": "Pregenerar el mapa: crear terreno nuevo al explorar es lo que más lag da.", "action": "goto_world" }));
        }
    }
    if kind == "lag" || kind == "cpu" {
        tips.push(json!({ "text": "Reiniciar el servidor: la memoria y el lag se acumulan con las horas.", "action": "restart" }));
    }
    if kind == "pc_memory" {
        let total = pc_memory().map(|x| x.1).unwrap_or(0);
        tips.push(json!({ "text": format!("Cierra programas que no estés usando (navegador, juegos…).{}", if total > 0 && m.ram_mb as u64 > total * 6 / 10 { format!(" El servidor tiene {:.1} GB de los {:.0} GB del PC: prueba a bajarle la RAM.", m.ram_mb as f64 / 1024.0, total as f64 / 1024.0) } else { String::new() }), "action": "goto_settings" }));
    }
    Some(json!({ "kind": kind, "time": time, "message": msg, "tips": tips }))
}

pub fn dismiss(srv: &Server) {
    srv.perf.lock().unwrap().advice = None;
}

#[cfg(windows)]
fn read_process(pid: u32) -> Option<(u64, u64)> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        let t_ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0;
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let m_ok = K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb) != 0;
        CloseHandle(h);
        if !(t_ok && m_ok) {
            return None;
        }
        let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        Some((ft(k) + ft(u), pmc.WorkingSetSize as u64))
    }
}

#[cfg(not(windows))]
fn read_process(_pid: u32) -> Option<(u64, u64)> {
    None
}

fn sample(srv: &Server, cpus: f64) {
    let pid = srv.pid.load(Ordering::SeqCst);
    let mut st = srv.perf.lock().unwrap();
    if pid == 0 {
        st.last = None;
        return;
    }
    let Some((cpu_time, mem)) = read_process(pid) else { return };
    let now = Instant::now();
    if let Some((last_pid, last_cpu, last_t)) = st.last {
        if last_pid != pid {
            st.samples.clear();
        } else {
            let wall = now.duration_since(last_t).as_secs_f64() * 1e7; // en unidades de 100 ns
            let cpu = if wall > 0.0 { (cpu_time.saturating_sub(last_cpu) as f64 / wall / cpus * 100.0).min(100.0) } else { 0.0 };
            let t = chrono::Local::now().timestamp_millis() as f64;
            st.samples.push_back([t, (cpu * 10.0).round() / 10.0, (mem / 1_048_576) as f64]);
            while st.samples.len() > KEEP {
                st.samples.pop_front();
            }
        }
    }
    st.last = Some((pid, cpu_time, now));
    check(srv, &mut st);
}

pub async fn sampler(app: AppState) {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let servers: Vec<Arc<Server>> = app.servers.lock().unwrap().values().cloned().collect();
        for s in servers {
            sample(&s, cpus);
        }
    }
}

pub fn get(srv: &Server) -> Value {
    let st = srv.perf.lock().unwrap();
    let running = srv.pid.load(Ordering::SeqCst) != 0;
    json!({
        "running": running,
        "ram_mb": srv.meta().ram_mb,
        "samples": if running { st.samples.iter().collect::<Vec<_>>() } else { vec![] },
        "pc_memory": pc_memory().map(|x| x.0),
    })
}

// ---------- lag ----------

/// ¿Tiene esta versión el comando /tick (1.20.3 o posterior)?
fn has_tick_command(mc: &str) -> bool {
    if mc.contains('w') || mc.contains("-pre") || mc.contains("-rc") {
        return true;
    }
    let p: Vec<u32> = mc.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    match p.first() {
        Some(1) => (p.get(1).copied().unwrap_or(0), p.get(2).copied().unwrap_or(0)) >= (20, 3),
        Some(_) => true,
        None => false,
    }
}

/// Número que sigue a `key` en la línea (ignora '*', espacios y ':').
fn number_after(line: &str, key: &str) -> Option<f64> {
    let rest = &line[line.find(key)? + key.len()..];
    let rest = rest.trim_start_matches(|c: char| c == ':' || c == ' ' || c == '*');
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    num.parse().ok()
}

fn parse(loader: &str, lines: &[String]) -> Option<(f64, Option<f64>)> {
    for l in lines {
        match loader {
            "paper" => {
                if let Some(i) = l.find("TPS from last") {
                    let tail = &l[i..];
                    let after = tail.split_once(':')?.1;
                    let first: String = after
                        .trim_start_matches(|c: char| c == ' ' || c == '*')
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '.')
                        .collect();
                    return first.parse().ok().map(|t: f64| (t.min(20.0), None));
                }
            }
            "forge" | "neoforge" => {
                if l.contains("Overall") {
                    let mspt = number_after(l, "Mean tick time").or_else(|| {
                        // «Overall: 20.000 TPS (1.234 ms/tick)»
                        let i = l.find("(")?;
                        let n: String = l[i + 1..].chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                        n.parse().ok()
                    });
                    let tps = number_after(l, "Mean TPS").or_else(|| number_after(l, "Overall"));
                    if let Some(t) = tps {
                        return Some((t.min(20.0), mspt));
                    }
                }
            }
            _ => {
                if let Some(mspt) = number_after(l, "Average time per tick") {
                    return Some(((1000.0 / mspt.max(0.001)).min(20.0), Some(mspt)));
                }
            }
        }
    }
    None
}

pub async fn measure(srv: &Arc<Server>) -> Result<Value> {
    if srv.status() != Status::Running {
        bail!("El servidor tiene que estar en línea para medir el lag");
    }
    let m = srv.meta();
    let cmd = match m.loader.as_str() {
        "paper" => "tps",
        "forge" => "forge tps",
        "neoforge" => "neoforge tps",
        _ if has_tick_command(&m.mc) => "tick query",
        _ => bail!("Minecraft {} no tiene un comando para medir el lag (llegó en la 1.20.3)", m.mc),
    };
    let lines = srv.command_capture(cmd, Duration::from_secs(4)).await?;
    let Some((tps, mspt)) = parse(&m.loader, &lines) else {
        bail!("El servidor no respondió con su TPS; mira la consola");
    };
    let tps = (tps * 10.0).round() / 10.0;
    let verdict = if tps >= 19.5 { "good" } else if tps >= 15.0 { "warn" } else { "bad" };
    Ok(json!({ "tps": tps, "mspt": mspt.map(|x| (x * 10.0).round() / 10.0), "verdict": verdict }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_con_tick() {
        assert!(has_tick_command("1.20.3"));
        assert!(has_tick_command("1.21.11"));
        assert!(has_tick_command("26.4"));
        assert!(!has_tick_command("1.20.1"));
        assert!(!has_tick_command("1.12.2"));
    }

    #[test]
    fn lee_tps() {
        let v = |s: &str| vec![s.to_string()];
        assert_eq!(parse("paper", &v("[INFO]: TPS from last 1m, 5m, 15m: *20.0, 19.8, 19.9")), Some((20.0, None)));
        assert_eq!(parse("fabric", &v("[INFO]: Average time per tick: 25.0ms (Target: 50.0ms)")), Some((20.0, Some(25.0))));
        assert_eq!(parse("vanilla", &v("[INFO]: Average time per tick: 100.0ms (Target: 50.0ms)")), Some((10.0, Some(100.0))));
        assert_eq!(parse("forge", &v("[INFO]: Overall: Mean tick time: 3.5 ms. Mean TPS: 20.000")), Some((20.0, Some(3.5))));
        assert_eq!(parse("neoforge", &v("[INFO]: Overall: 18.500 TPS (54.054 ms/tick)")), Some((18.5, Some(54.054))));
    }
}
