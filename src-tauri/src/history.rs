//! Historial del chat y de quién entra y sale, leído de los logs del servidor.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use serde_json::{json, Value};

use crate::runtime::Server;

#[derive(Debug, PartialEq, Clone)]
pub struct Event {
    pub time: String,
    /// chat, me, join, leave, say, death, advancement
    pub kind: &'static str,
    pub player: String,
    pub text: String,
    /// En «leave»: minutos que estuvo conectado.
    pub mins: Option<u32>,
}

/// Principios de los mensajes de muerte de Minecraft (después del nombre).
const DEATHS: &[&str] = &[
    "was ", "drowned", "died", "fell ", "hit the ground", "burned", "went up in flames", "walked into", "tried to swim",
    "blew up", "suffocated", "starved", "froze", "withered", "experienced kinetic", "discovered the floor",
    "didn't want to live", "left the confines", "went off with a bang", "fell off", "fell out",
];

fn valid_player(n: &str) -> bool {
    // Nombres de Java (3-16, letras, números y _) y de Bedrock con prefijo (p. ej. ".Pepe").
    let n = n.trim_start_matches(['.', '*']);
    (1..=20).contains(&n.len()) && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ' ')
}

/// Hora (HH:MM:SS) del principio de la línea en los formatos de Vanilla/Fabric, Paper y Forge.
fn time_of(line: &str) -> Option<String> {
    let inner = line.strip_prefix('[')?.split(']').next()?;
    let t = inner.split_whitespace().find(|w| w.len() >= 8 && w.as_bytes()[2] == b':' && w.as_bytes()[5] == b':')?;
    Some(t[..8].to_string())
}

pub fn parse_line(line: &str) -> Option<Event> {
    let time = time_of(line)?;
    let idx = line.find("]: ")?;
    let head = &line[..idx + 1];
    // Solo mensajes del hilo principal del servidor o de su chat (no de mods).
    if !(head.contains("Server thread") || head.contains("INFO]") || head.contains("/INFO")) {
        return None;
    }
    let msg = line[idx + 3..].trim_end();
    let msg = msg.strip_prefix("[Not Secure] ").unwrap_or(msg);
    let ev = |kind, player: &str, text: &str| Some(Event { time: time.clone(), kind, player: player.to_string(), text: text.to_string(), mins: None });
    if let Some(rest) = msg.strip_prefix('<') {
        let (name, text) = rest.split_once("> ")?;
        return if valid_player(name) { ev("chat", name, text) } else { None };
    }
    if let Some(name) = msg.strip_suffix(" joined the game") {
        return if valid_player(name) { ev("join", name, "") } else { None };
    }
    if let Some(name) = msg.strip_suffix(" left the game") {
        return if valid_player(name) { ev("leave", name, "") } else { None };
    }
    for (mark, _) in [(" has made the advancement [", ()), (" has completed the challenge [", ()), (" has reached the goal [", ())] {
        if let Some((name, rest)) = msg.split_once(mark) {
            return if valid_player(name) { ev("advancement", name, rest.trim_end_matches(']')) } else { None };
        }
    }
    if let Some(rest) = msg.strip_prefix("[Server] ") {
        return ev("say", "Servidor", rest);
    }
    if let Some(rest) = msg.strip_prefix("* ") {
        let (name, text) = rest.split_once(' ')?;
        return if valid_player(name) && !name.is_empty() { ev("me", name, text) } else { None };
    }
    None
}

/// «Steve was slain by Zombie»: solo si Steve está conectado (así no se confunde con otros mensajes).
fn death(line: &str, time: &str, online: &HashMap<String, (u32, u32)>) -> Option<Event> {
    let idx = line.find("]: ")?;
    if !line[..idx + 1].contains("INFO") {
        return None;
    }
    let msg = line[idx + 3..].trim_end();
    let (name, rest) = online.keys().filter_map(|n| msg.strip_prefix(n.as_str()).and_then(|r| r.strip_prefix(' ')).map(|r| (n, r))).next()?;
    if !DEATHS.iter().any(|d| rest.starts_with(d)) || rest.starts_with("was kicked") {
        return None;
    }
    Some(Event { time: time.to_string(), kind: "death", player: name.clone(), text: rest.to_string(), mins: None })
}

/// Días de cada línea de un log. Minecraft no escribe la fecha, así que se toma la del nombre
/// del archivo (día en que empezó) o, en latest.log, la de su última escritura, y se cuenta
/// cada vez que la hora vuelve atrás (pasó la medianoche).
pub fn dated_events(text: &str, start: Option<chrono::NaiveDate>, end: Option<chrono::NaiveDate>) -> Vec<(String, Event)> {
    let mut out: Vec<(u32, Event)> = vec![];
    let (mut prev, mut turns) = (String::new(), 0u32);
    let mut online: HashMap<String, (u32, u32)> = HashMap::new(); // jugador → (vueltas, segundos del día)
    let secs = |t: &str| -> u32 { t.split(':').filter_map(|x| x.parse::<u32>().ok()).fold(0, |a, x| a * 60 + x) };
    for line in text.lines() {
        let Some(t) = time_of(line) else { continue };
        if !prev.is_empty() && t < prev {
            turns += 1;
        }
        prev = t.clone();
        let ev = parse_line(line).or_else(|| death(line, &t, &online));
        if let Some(mut e) = ev {
            match e.kind {
                "join" => {
                    online.insert(e.player.clone(), (turns, secs(&t)));
                }
                "leave" => {
                    if let Some((tn, s0)) = online.remove(&e.player) {
                        let total = (turns - tn) * 86_400 + secs(&t);
                        e.mins = Some(total.saturating_sub(s0) / 60);
                    }
                }
                _ => {}
            }
            out.push((turns, e));
        }
    }
    out.into_iter()
        .filter_map(|(n, e)| {
            let d = match (start, end) {
                (Some(s), _) => s + chrono::Days::new(n as u64),
                (None, Some(e)) => e - chrono::Days::new((turns - n) as u64),
                _ => return None,
            };
            Some((d.format("%Y-%m-%d").to_string(), e))
        })
        .collect()
}

type Cached = (std::time::SystemTime, u64, Arc<Vec<(String, Event)>>);
static CACHE: LazyLock<Mutex<HashMap<PathBuf, Cached>>> = LazyLock::new(Default::default);

/// Eventos de un archivo de log (guardados mientras el archivo no cambie).
fn events_of(path: &Path) -> Arc<Vec<(String, Event)>> {
    let Ok(md) = std::fs::metadata(path) else { return Arc::default() };
    let (mtime, len) = (md.modified().unwrap_or(std::time::UNIX_EPOCH), md.len());
    if let Some((t, l, ev)) = CACHE.lock().unwrap().get(path) {
        if *t == mtime && *l == len {
            return ev.clone();
        }
    }
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let named = name.get(..10).and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
    let modified = chrono::DateTime::<chrono::Local>::from(mtime).date_naive();
    let text = crate::logs::read_text(path).unwrap_or_default();
    let ev = Arc::new(if named.is_some() { dated_events(&text, named, None) } else { dated_events(&text, None, Some(modified)) });
    CACHE.lock().unwrap().insert(path.to_path_buf(), (mtime, len, ev.clone()));
    ev
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(String, PathBuf)> = std::fs::read_dir(dir.join("logs"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    // Orden: por nombre (fecha y número); latest.log, el último.
                    if n == "latest.log" {
                        return Some(("9999".to_string(), e.path()));
                    }
                    let day = n.get(..10).filter(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())?;
                    let num: u32 = n.get(11..)?.split('.').next()?.parse().ok()?;
                    n.ends_with(".log.gz").then(|| (format!("{day}-{num:05}"), e.path()))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    let skip = v.len().saturating_sub(120);
    v.into_iter().skip(skip).map(|(_, p)| p).collect()
}

pub fn search(srv: &Server, query: &str, player: &str, day: &str, kind: &str) -> Value {
    let q = query.trim().to_lowercase();
    let mut out: Vec<Value> = vec![];
    let mut days = BTreeSet::new();
    let mut players = BTreeSet::new();
    let mut total = 0usize;
    for path in files(&srv.dir).iter().rev() {
        let evs = events_of(path);
        for (d, e) in evs.iter().rev() {
            days.insert(d.clone());
            if e.kind != "say" {
                players.insert(e.player.clone());
            }
            if !day.is_empty() && d != day {
                continue;
            }
            if !player.is_empty() && !e.player.eq_ignore_ascii_case(player) {
                continue;
            }
            match kind {
                "chat" if !matches!(e.kind, "chat" | "me" | "say") => continue,
                "sessions" if !matches!(e.kind, "join" | "leave") => continue,
                "events" if !matches!(e.kind, "death" | "advancement") => continue,
                _ => {}
            }
            if !q.is_empty() && !e.text.to_lowercase().contains(&q) && !e.player.to_lowercase().contains(&q) {
                continue;
            }
            total += 1;
            if out.len() < 600 {
                out.push(json!({ "day": d, "time": e.time, "kind": e.kind, "player": e.player, "text": e.text, "mins": e.mins }));
            }
        }
    }
    json!({
        "events": out,
        "total": total,
        "days": days.into_iter().rev().collect::<Vec<_>>(),
        "players": players.into_iter().collect::<Vec<_>>(),
    })
}

/// Resumen de cada jugador: los últimos 7 días y desde que hay registros.
pub fn summary(srv: &Server) -> Value {
    #[derive(Default)]
    struct P {
        week: [u32; 5],  // minutos, sesiones, mensajes, muertes, logros
        total: [u32; 5],
        last: String,
        days: BTreeSet<String>,
    }
    let since = (chrono::Local::now().date_naive() - chrono::Days::new(6)).format("%Y-%m-%d").to_string();
    let mut map: std::collections::BTreeMap<String, P> = Default::default();
    for path in files(&srv.dir) {
        for (d, e) in events_of(&path).iter() {
            if e.kind == "say" {
                continue;
            }
            let p = map.entry(e.player.clone()).or_default();
            let slot = match e.kind {
                "leave" => Some(0),
                "join" => Some(1),
                "chat" | "me" => Some(2),
                "death" => Some(3),
                "advancement" => Some(4),
                _ => None,
            };
            if let Some(i) = slot {
                let n = if i == 0 { e.mins.unwrap_or(0) } else { 1 };
                p.total[i] += n;
                if *d >= since {
                    p.week[i] += n;
                }
            }
            if *d >= since {
                p.days.insert(d.clone());
            }
            let when = format!("{d} {}", e.time);
            if when > p.last {
                p.last = when;
            }
        }
    }
    let mut v: Vec<Value> = map
        .into_iter()
        .map(|(name, p)| {
            let f = |a: [u32; 5]| json!({ "mins": a[0], "sessions": a[1], "messages": a[2], "deaths": a[3], "advancements": a[4] });
            json!({ "player": name, "week": f(p.week), "total": f(p.total), "last": p.last, "days_week": p.days.len() })
        })
        .collect();
    v.sort_by(|a, b| {
        let k = |x: &Value| (x["week"]["mins"].as_u64().unwrap_or(0), x["week"]["sessions"].as_u64().unwrap_or(0), x["last"].as_str().unwrap_or("").to_string());
        k(b).cmp(&k(a))
    });
    json!({ "players": v, "since": since })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formatos() {
        let e = parse_line("[18:03:11] [Server thread/INFO]: <Steve> hola a todos").unwrap();
        assert_eq!((e.kind, e.player.as_str(), e.text.as_str(), e.time.as_str()), ("chat", "Steve", "hola a todos", "18:03:11"));
        let e = parse_line("[18:03:11 INFO]: [Not Secure] <Alex> qué tal").unwrap();
        assert_eq!((e.kind, e.player.as_str()), ("chat", "Alex"));
        let e = parse_line("[20Dec2026 18:03:11.123] [Server thread/INFO] [net.minecraft.server.MinecraftServer/]: Steve joined the game").unwrap();
        assert_eq!((e.kind, e.time.as_str()), ("join", "18:03:11"));
        assert_eq!(parse_line("[18:03:11] [Server thread/INFO]: Steve left the game").unwrap().kind, "leave");
        assert_eq!(parse_line("[18:03:11] [Server thread/INFO]: [Server] reinicio en 5").unwrap().kind, "say");
        assert!(parse_line("[18:03:11] [Server thread/INFO]: Done (3.2s)! For help, type \"help\"").is_none());
        assert!(parse_line("[18:03:11] [Server thread/INFO]: <un nombre larguísimo de verdad> x").is_none());
        let e = parse_line("[18:03:11] [Server thread/INFO]: Steve has made the advancement [Diamonds!]").unwrap();
        assert_eq!((e.kind, e.text.as_str()), ("advancement", "Diamonds!"));
    }
    #[test]
    fn muertes_y_sesiones() {
        let t = "[10:00:00] [Server thread/INFO]: Steve joined the game\n[10:05:00] [Server thread/INFO]: Steve was slain by Zombie\n[10:06:00] [Server thread/INFO]: Alex was slain by Zombie\n[11:20:30] [Server thread/INFO]: Steve left the game\n";
        let v = dated_events(t, chrono::NaiveDate::from_ymd_opt(2026, 12, 20), None);
        let kinds: Vec<&str> = v.iter().map(|x| x.1.kind).collect();
        assert_eq!(kinds, ["join", "death", "leave"]); // Alex no estaba conectado: no cuenta
        assert_eq!(v[2].1.mins, Some(80));
    }
    #[test]
    fn medianoche() {
        let t = "[23:50:00] [Server thread/INFO]: <Steve> casi las doce
[00:10:00] [Server thread/INFO]: <Steve> ya es mañana
";
        let hoy = chrono::NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        let v = dated_events(t, None, Some(hoy));
        assert_eq!((v[0].0.as_str(), v[1].0.as_str()), ("2026-12-19", "2026-12-20"));
        let v = dated_events(t, Some(hoy), None);
        assert_eq!((v[0].0.as_str(), v[1].0.as_str()), ("2026-12-20", "2026-12-21"));
    }
}
