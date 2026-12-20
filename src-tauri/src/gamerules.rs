//! Reglas del juego (gamerule) con nombres en español.
//!
//! Los nombres cambian según la versión (keepInventory → keep_inventory en las nuevas), así
//! que se prueban los conocidos y se recuerda cuál responde. Con el servidor apagado, los
//! cambios se guardan y se aplican en cuanto se enciende.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::runtime::{Ev, Server, Status};

pub struct Rule {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    /// None: sí/no. Some((mín, máx)): número.
    pub range: Option<(i64, i64)>,
    pub names: &'static [&'static str],
}

pub const RULES: &[Rule] = &[
    Rule { key: "keep_inventory", label: "Conservar el inventario al morir", help: "No se pierden los objetos ni la experiencia.", range: None, names: &["keepInventory", "keep_inventory"] },
    Rule { key: "mob_griefing", label: "Las criaturas rompen bloques", help: "Explosiones de creeper, endermans que cogen bloques…", range: None, names: &["mobGriefing", "mob_griefing"] },
    Rule { key: "daylight", label: "Ciclo de día y noche", help: "Si lo quitas, la hora se queda fija.", range: None, names: &["doDaylightCycle", "advance_time"] },
    Rule { key: "weather", label: "Cambia el tiempo", help: "Lluvia y tormentas.", range: None, names: &["doWeatherCycle", "advance_weather"] },
    Rule { key: "mob_spawning", label: "Aparecen criaturas", help: "Animales y monstruos de forma natural.", range: None, names: &["doMobSpawning", "spawn_mobs"] },
    Rule { key: "insomnia", label: "Phantoms si no duermes", help: "Aparecen tras varias noches sin dormir.", range: None, names: &["doInsomnia", "spawn_phantoms"] },
    Rule { key: "fire", label: "El fuego se extiende", help: "", range: None, names: &["doFireTick", "fire_spread"] },
    Rule { key: "pvp", label: "Los jugadores pueden atacarse", help: "", range: None, names: &["pvp"] },
    Rule { key: "fall_damage", label: "Daño por caída", help: "", range: None, names: &["fallDamage", "fall_damage"] },
    Rule { key: "regeneration", label: "La vida se regenera sola", help: "Con la barra de comida llena.", range: None, names: &["naturalRegeneration", "natural_health_regeneration"] },
    Rule { key: "immediate_respawn", label: "Reaparecer sin pantalla de muerte", help: "", range: None, names: &["doImmediateRespawn", "immediate_respawn"] },
    Rule { key: "advancements", label: "Anunciar logros en el chat", help: "", range: None, names: &["announceAdvancements", "show_advancement_messages"] },
    Rule { key: "sleep_percent", label: "Jugadores que deben dormir para pasar la noche (%)", help: "0 = basta con uno.", range: Some((0, 100)), names: &["playersSleepingPercentage", "players_sleeping_percentage"] },
    Rule { key: "spawn_radius", label: "Radio de aparición (bloques)", help: "Lo lejos del punto de inicio que apareces.", range: Some((0, 64)), names: &["spawnRadius", "respawn_radius"] },
];

fn rule(key: &str) -> Option<&'static Rule> {
    RULES.iter().find(|r| r.key == key)
}

/// "Gamerule keepInventory is currently set to: false" → ("keepInventory", "false").
fn parse(line: &str) -> Option<(String, String)> {
    let msg = line.rsplit("]: ").next().unwrap_or(line).trim();
    let rest = msg.strip_prefix("Gamerule ")?;
    let (name, after) = rest.split_once(' ')?;
    let value = after.rsplit(": ").next()?.trim();
    if !(after.contains("set to") || after.contains("is now")) {
        return None;
    }
    let name = name.trim_start_matches("minecraft:").to_string();
    Some((name, value.to_string()))
}

/// Pregunta al servidor varias reglas a la vez y devuelve nombre → valor.
async fn query(srv: &Server, names: &[&str]) -> BTreeMap<String, String> {
    let mut rx = srv.tx.subscribe();
    for n in names {
        let _ = srv.send(&format!("gamerule {n}")).await;
    }
    let mut out = BTreeMap::new();
    let _ = tokio::time::timeout(Duration::from_millis(2500), async {
        while let Ok(ev) = rx.recv().await {
            if let Ev::Log(l) = ev {
                if let Some((n, v)) = parse(&l) {
                    out.insert(n, v);
                    if out.len() >= names.len() {
                        break;
                    }
                }
            }
        }
    })
    .await;
    out
}

/// Descubre qué nombre usa esta versión para cada regla, y su valor actual.
async fn discover(srv: &Server) -> BTreeMap<&'static str, (String, String)> {
    let mut found = BTreeMap::new();
    let known = srv.meta().gamerule_names.clone();
    // Primera ronda: el nombre ya conocido (o el clásico); segunda: el de las versiones nuevas.
    for round in 0..2 {
        let mut ask: Vec<&str> = vec![];
        for r in RULES {
            if found.contains_key(r.key) {
                continue;
            }
            let n = match (round, known.get(r.key)) {
                (0, Some(k)) => r.names.iter().find(|n| **n == k.as_str()).copied(),
                (0, None) => r.names.first().copied(),
                (_, Some(_)) => None,
                (_, None) => r.names.get(1).copied(),
            };
            if let Some(n) = n {
                ask.push(n);
            }
        }
        if ask.is_empty() {
            break;
        }
        let got = query(srv, &ask).await;
        for r in RULES {
            for n in r.names {
                if let Some(v) = got.get(*n) {
                    found.entry(r.key).or_insert_with(|| (n.to_string(), v.clone()));
                }
            }
        }
    }
    let mut m = srv.meta.lock().unwrap();
    for (k, (n, _)) in &found {
        m.gamerule_names.insert(k.to_string(), n.clone());
    }
    drop(m);
    let _ = srv.save();
    found
}

pub async fn get(srv: &Arc<Server>) -> Value {
    let m = srv.meta();
    let running = srv.status() == Status::Running;
    let found = if running { discover(srv).await } else { BTreeMap::new() };
    let rules: Vec<Value> = RULES
        .iter()
        .filter(|r| !running || found.contains_key(r.key))
        .map(|r| {
            let pending = m.pending_gamerules.get(r.key).cloned();
            let value = pending.clone().or_else(|| found.get(r.key).map(|(_, v)| v.clone()));
            json!({
                "key": r.key, "label": r.label, "help": r.help,
                "number": r.range.is_some(), "min": r.range.map(|x| x.0), "max": r.range.map(|x| x.1),
                "value": value, "pending": pending.is_some(),
            })
        })
        .collect();
    json!({ "running": running, "rules": rules })
}

fn check_value(r: &Rule, v: &str) -> Result<String> {
    match r.range {
        None => match v {
            "true" | "false" => Ok(v.to_string()),
            _ => bail!("Valor no válido"),
        },
        Some((lo, hi)) => match v.parse::<i64>() {
            Ok(n) if (lo..=hi).contains(&n) => Ok(n.to_string()),
            _ => bail!("Pon un número entre {lo} y {hi}"),
        },
    }
}

pub async fn set(srv: &Arc<Server>, key: &str, value: &str) -> Result<String> {
    let r = rule(key).ok_or_else(|| anyhow::anyhow!("Regla desconocida"))?;
    let v = check_value(r, value)?;
    if srv.status() == Status::Running {
        let name = match srv.meta().gamerule_names.get(key) {
            Some(n) => n.clone(),
            None => discover(srv).await.get(key).map(|x| x.0.clone()).ok_or_else(|| anyhow::anyhow!("Esta versión no tiene esa regla"))?,
        };
        srv.log(format!("> gamerule {name} {v}"));
        srv.send(&format!("gamerule {name} {v}")).await?;
        srv.meta.lock().unwrap().pending_gamerules.remove(key);
        srv.save()?;
        Ok(format!("{}: aplicado.", r.label))
    } else {
        srv.meta.lock().unwrap().pending_gamerules.insert(key.to_string(), v);
        srv.save()?;
        Ok(format!("{}: se aplicará al encender el servidor.", r.label))
    }
}

/// Tras encender: aplica los cambios guardados con el servidor apagado.
pub async fn after_start(srv: Arc<Server>) {
    let mut rx = srv.status.subscribe();
    loop {
        match *rx.borrow_and_update() {
            Status::Running => break,
            Status::Stopped => return,
            _ => {}
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
    let pending = srv.meta().pending_gamerules.clone();
    if pending.is_empty() {
        return;
    }
    let found = discover(&srv).await;
    for (k, v) in pending {
        if let Some((name, _)) = found.get(k.as_str()) {
            srv.log(format!("> gamerule {name} {v}"));
            let _ = srv.send(&format!("gamerule {name} {v}")).await;
        } else {
            srv.log(format!("[JKHostMC] La regla «{k}» no existe en esta versión; se descarta."));
        }
    }
    srv.meta.lock().unwrap().pending_gamerules.clear();
    let _ = srv.save();
    srv.log("[JKHostMC] ✔ Reglas del juego aplicadas.");
}

#[cfg(test)]
mod tests {
    use super::parse;
    #[test]
    fn lee_gamerule() {
        assert_eq!(
            parse("[12:00:00] [Server thread/INFO]: Gamerule keepInventory is currently set to: false"),
            Some(("keepInventory".into(), "false".into()))
        );
        assert_eq!(
            parse("[Server thread/INFO]: Gamerule minecraft:keep_inventory is now set to: true"),
            Some(("keep_inventory".into(), "true".into()))
        );
        assert_eq!(parse("Unknown or incomplete command"), None);
    }
}
