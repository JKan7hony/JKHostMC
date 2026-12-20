//! Estadísticas de jugadores, leídas de los archivos del mundo (stats/<uuid>.json).

use std::{collections::HashMap, path::Path};

use serde_json::{json, Value};

use crate::{runtime::Server, worlds};

fn millis(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

fn names(dir: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for f in ["usercache.json", "whitelist.json", "ops.json"] {
        if let Ok(t) = std::fs::read_to_string(dir.join(f)) {
            if let Ok(Value::Array(a)) = serde_json::from_str::<Value>(&t) {
                for e in a {
                    if let (Some(u), Some(n)) = (e["uuid"].as_str(), e["name"].as_str()) {
                        out.entry(u.to_lowercase()).or_insert_with(|| n.to_string());
                    }
                }
            }
        }
    }
    out
}

fn custom(s: &Value, key: &str) -> f64 {
    s["stats"]["minecraft:custom"][format!("minecraft:{key}")].as_f64().unwrap_or(0.0)
}

fn sum(s: &Value, group: &str) -> f64 {
    s["stats"][format!("minecraft:{group}")]
        .as_object()
        .map(|o| o.values().filter_map(|v| v.as_f64()).sum())
        .unwrap_or(0.0)
}

pub fn read(srv: &Server) -> Value {
    let world = srv.dir.join(worlds::active(srv));
    let names = names(&srv.dir);
    let online: Vec<String> = srv.players.lock().unwrap().iter().cloned().collect();
    let mut players = vec![];
    if let Ok(rd) = std::fs::read_dir(world.join("stats")) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(uuid) = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()) else { continue };
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Ok(s) = std::fs::read_to_string(&p).map(|t| serde_json::from_str::<Value>(&t).unwrap_or(Value::Null)) else { continue };
            // Tiempo de juego en ticks (20 por segundo); el nombre cambió en la 1.17.
            let ticks = custom(&s, "play_time").max(custom(&s, "play_one_minute"));
            let cm = ["walk_one_cm", "sprint_one_cm", "crouch_one_cm", "swim_one_cm", "fly_one_cm", "boat_one_cm", "horse_one_cm", "minecart_one_cm", "elytra_one_cm", "walk_on_water_one_cm", "walk_under_water_one_cm"]
                .iter()
                .map(|k| custom(&s, k))
                .sum::<f64>();
            let name = names.get(&uuid).cloned();
            let last = millis(&world.join("playerdata").join(format!("{uuid}.dat"))).or_else(|| millis(&p));
            players.push(json!({
                "uuid": uuid,
                "name": name,
                "online": name.as_ref().is_some_and(|n| online.contains(n)),
                "hours": (ticks / 20.0 / 3600.0 * 10.0).round() / 10.0,
                "last_seen": last,
                "sessions": custom(&s, "leave_game"),
                "deaths": custom(&s, "deaths"),
                "mob_kills": custom(&s, "mob_kills"),
                "player_kills": custom(&s, "player_kills"),
                "km": (cm / 100_000.0 * 10.0).round() / 10.0,
                "mined": sum(&s, "mined"),
                "placed": sum(&s, "used"),
            }));
        }
    }
    players.sort_by(|a, b| b["hours"].as_f64().partial_cmp(&a["hours"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    json!({ "players": players, "world": worlds::active(srv) })
}
