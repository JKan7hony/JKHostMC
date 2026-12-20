//! Diagnóstico de caídas: lee el informe de cierre y la consola, y explica en español qué
//! pasó, qué mod parece el culpable y qué hacer.

use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::Server;

const FILE: &str = "cubohost-diagnostico.json";

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Diagnosis {
    pub time: i64,
    /// java, memory, port, deps, client_only, duplicate, mixin, world, error
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub advice: Vec<String>,
    pub mod_name: Option<String>,
    pub mod_file: Option<String>,
    /// Mod que falta (para buscarlo en Modrinth).
    pub missing: Option<String>,
    pub evidence: Vec<String>,
    pub report: Option<String>,
}

impl Diagnosis {
    /// ¿Volver a arrancar solo serviría de algo? En estos casos fallará igual.
    pub fn retry_useless(&self) -> bool {
        matches!(self.kind.as_str(), "java" | "port" | "deps" | "client_only" | "duplicate")
    }
    pub fn summary(&self) -> String {
        match &self.mod_name {
            Some(m) if !self.title.contains(m.as_str()) => format!("{} Parece que el culpable es «{m}».", self.title),
            _ => self.title.clone(),
        }
    }
}

// ---------- índice de mods: qué jar tiene cada paquete ----------

pub struct ModInfo {
    pub file: String,
    pub id: Option<String>,
    pub name: String,
    prefixes: Vec<String>,
}

fn toml_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix(key) {
            let rest = rest.trim_start();
            if let Some(v) = rest.strip_prefix('=') {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() && !v.starts_with("${") {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn read_entry(z: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<String> {
    let mut e = z.by_name(name).ok()?;
    if e.size() > 512 * 1024 {
        return None;
    }
    let mut s = String::new();
    e.read_to_string(&mut s).ok()?;
    Some(s)
}

fn mod_info(path: &Path) -> Option<ModInfo> {
    let file = path.file_name()?.to_string_lossy().to_string();
    let mut z = zip::ZipArchive::new(std::fs::File::open(path).ok()?).ok()?;
    let mut id = None;
    let mut name = None;
    if let Some(j) = read_entry(&mut z, "fabric.mod.json").or_else(|| read_entry(&mut z, "quilt.mod.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&j) {
            id = v["id"].as_str().or(v["quilt_loader"]["id"].as_str()).map(String::from);
            name = v["name"].as_str().or(v["quilt_loader"]["metadata"]["name"].as_str()).map(String::from);
        }
    }
    for t in ["META-INF/neoforge.mods.toml", "META-INF/mods.toml"] {
        if id.is_none() {
            if let Some(text) = read_entry(&mut z, t) {
                id = toml_value(&text, "modId");
                name = toml_value(&text, "displayName");
            }
        }
    }
    if id.is_none() {
        if let Some(text) = read_entry(&mut z, "plugin.yml").or_else(|| read_entry(&mut z, "paper-plugin.yml")) {
            name = text.lines().find_map(|l| l.strip_prefix("name:")).map(|v| v.trim().trim_matches('"').to_string());
            id = name.as_ref().map(|n| n.to_lowercase());
        }
    }
    let mut prefixes: Vec<String> = vec![];
    for i in 0..z.len() {
        let Ok(e) = z.by_index_raw(i) else { continue };
        let n = e.name().replace('\\', "/");
        if !n.ends_with(".class") || n.starts_with("META-INF") {
            continue;
        }
        let parts: Vec<&str> = n.split('/').collect();
        if parts.len() < 3 {
            continue;
        }
        let p = parts[..parts.len().min(4) - 1].join("/");
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
        if prefixes.len() > 40 {
            break;
        }
    }
    let name = name.unwrap_or_else(|| file.trim_end_matches(".jar").to_string());
    Some(ModInfo { file, id, name, prefixes })
}

pub fn mods_folder(srv: &Server) -> PathBuf {
    srv.dir.join(if srv.meta().loader == "paper" { "plugins" } else { "mods" })
}

pub fn index(srv: &Server) -> Vec<ModInfo> {
    std::fs::read_dir(mods_folder(srv))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "jar"))
                .filter_map(|e| mod_info(&e.path()))
                .collect()
        })
        .unwrap_or_default()
}

const VANILLA: &[&str] = &[
    "java.", "javax.", "jdk.", "sun.", "com.sun.", "net.minecraft.", "com.mojang.", "net.fabricmc.", "org.spongepowered.",
    "cpw.mods.", "net.minecraftforge.", "net.neoforged.", "io.netty.", "com.google.", "org.apache.", "it.unimi.", "org.slf4j.",
    "io.papermc.", "org.bukkit.", "org.spigotmc.", "com.destroystokyo.", "org.objectweb.", "kotlin.", "kotlinx.", "org.jetbrains.",
    "com.llamalad7.", "MC-BOOTSTRAP", "knot", "org.quiltmc.", "ca.spottedleaf.", "com.electronwill.", "org.yaml.", "net.md_5.",
];

fn find_by_id<'a>(idx: &'a [ModInfo], id: &str) -> Option<&'a ModInfo> {
    let id = id.trim().trim_matches(['\'', '"', '(', ')', ',']).to_lowercase();
    idx.iter().find(|m| m.id.as_deref().is_some_and(|x| x.to_lowercase() == id) || m.name.to_lowercase() == id)
}

/// Primer marco de la traza que no es de Minecraft ni de librerías comunes → su mod.
fn from_stack<'a>(idx: &'a [ModInfo], lines: &[&str]) -> Option<&'a ModInfo> {
    for l in lines {
        let t = l.trim();
        let Some(frame) = t.strip_prefix("at ") else { continue };
        // "knot//com.x.y.m(F.java:1) ~[a.jar:?]" o "TRANSFORMER/mod@1/com.x.y.m(...)"
        let frame = frame.split('(').next().unwrap_or(frame);
        let frame = frame.rsplit('/').next().unwrap_or(frame);
        if VANILLA.iter().any(|v| frame.starts_with(v)) {
            continue;
        }
        let class_path = frame.replace('.', "/");
        let best = idx
            .iter()
            .filter_map(|m| m.prefixes.iter().filter(|p| class_path.starts_with(&format!("{p}/"))).map(|p| p.len()).max().map(|l| (l, m)))
            .max_by_key(|(l, _)| *l);
        if let Some((_, m)) = best {
            return Some(m);
        }
    }
    None
}

fn first_quoted(s: &str) -> Option<String> {
    let a = s.find('\'')?;
    let rest = &s[a + 1..];
    let b = rest.find('\'')?;
    Some(rest[..b].to_string())
}

/// Último informe de cierre si es reciente.
fn recent_report(dir: &Path, max_age: Duration, since: Option<std::time::SystemTime>) -> Option<PathBuf> {
    std::fs::read_dir(dir.join("crash-reports"))
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .filter(|(t, _)| t.elapsed().map(|a| a < max_age).unwrap_or(false) && since.is_none_or(|s| *t >= s))
        .max_by_key(|(t, _)| *t)
        .map(|(_, p)| p)
}

/// Analiza el texto (informe + consola).
pub fn analyze(text: &str, idx: &[ModInfo], ram_mb: u32) -> Diagnosis {
    let lines: Vec<&str> = text.lines().collect();
    let has = |s: &str| text.contains(s);
    let grab = |pred: &dyn Fn(&str) -> bool, n: usize| -> Vec<String> {
        lines.iter().filter(|l| pred(l)).take(n).map(|l| l.trim().chars().take(300).collect()).collect()
    };
    let mut d = Diagnosis { kind: "error".into(), ..Default::default() };
    let set_mod = |d: &mut Diagnosis, m: Option<&ModInfo>| {
        if let Some(m) = m {
            d.mod_name = Some(m.name.clone());
            d.mod_file = Some(m.file.clone());
        }
    };

    if has("UnsupportedClassVersionError") || has("compiled by a more recent version of the Java Runtime") {
        d.kind = "java".into();
        d.title = "Hay algo que necesita una versión de Java más nueva.".into();
        d.evidence = grab(&|l| l.contains("UnsupportedClassVersionError") || l.contains("more recent version"), 3);
        let cls = d.evidence.first().and_then(|l| l.split_whitespace().find(|w| w.contains('/') || w.matches('.').count() > 2)).map(|c| c.replace('/', "."));
        if let Some(c) = cls {
            set_mod(&mut d, from_stack(idx, &[&format!("at {c}")]));
        }
        d.advice = vec![
            "Si es un mod, seguramente es para una versión más nueva de Minecraft: descarga la versión que corresponda a la tuya.".into(),
            "Si no hay ningún mod señalado, pulsa «Reinstalar archivos del servidor» en Ajustes para que JKHostMC descargue el Java correcto.".into(),
        ];
    } else if has("java.lang.OutOfMemoryError") {
        d.kind = "memory".into();
        d.title = "El servidor se quedó sin memoria RAM.".into();
        d.evidence = grab(&|l| l.contains("OutOfMemoryError"), 2);
        d.advice = vec![
            format!("Sube la RAM en Ajustes (ahora tiene {:.1} GB). Con mods suele hacer falta 6 GB o más.", ram_mb as f64 / 1024.0),
            "Si ya tiene bastante, baja la distancia de visión en Ajustes o pregenera el mapa en la pestaña Mundo.".into(),
        ];
    } else if has("FAILED TO BIND TO PORT") || has("Address already in use") {
        d.kind = "port".into();
        d.title = "El puerto del servidor ya lo está usando otro programa.".into();
        d.evidence = grab(&|l| l.contains("BIND TO PORT") || l.contains("Address already in use"), 2);
        d.advice = vec![
            "Comprueba que no tienes otro servidor de Minecraft encendido (de JKHostMC o de otro programa).".into(),
            "Si hace falta, cambia «server-port» en Ajustes → Opciones avanzadas.".into(),
        ];
    } else if lines.iter().any(|l| l.contains("requires") && (l.contains("which is missing") || l.contains("wrong version is present"))) {
        d.kind = "deps".into();
        d.evidence = grab(&|l| l.contains("requires") && (l.contains("which is missing") || l.contains("wrong version")), 6);
        let first = d.evidence.first().cloned().unwrap_or_default();
        if let Some(who) = first_quoted(&first) {
            d.mod_name = Some(who.clone());
            d.mod_file = idx.iter().find(|m| m.name == who).map(|m| m.file.clone());
        }
        // "requires any version of fabric-api, which is missing!" → fabric-api
        d.missing = first.split(" of ").nth(1).and_then(|r| r.split([',', ' ']).next()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        d.title = match (&d.mod_name, &d.missing) {
            (Some(m), Some(x)) if first.contains("which is missing") => format!("A «{m}» le falta otro mod que necesita: {x}."),
            (Some(m), Some(x)) => format!("«{m}» necesita otra versión de {x}."),
            _ => "Faltan mods que otros mods necesitan.".into(),
        };
        d.advice = vec![
            match &d.missing {
                Some(x) => format!("Busca «{x}» en la pestaña Mods e instálalo (o actualízalo), o quita el mod que lo pide."),
                None => "Instala los mods que faltan desde la pestaña Mods, o quita el que los pide.".into(),
            },
            "Las demás líneas de abajo dicen si falta algo más.".into(),
        ];
    } else if has("Missing or unsupported mandatory dependencies") {
        d.kind = "deps".into();
        d.evidence = grab(&|l| l.contains("Mod ID:") && l.contains("Requested by"), 6);
        let first = d.evidence.first().cloned().unwrap_or_default();
        let parts: Vec<String> = first.split('\'').map(String::from).collect();
        // Mod ID: 'x', Requested by: 'y', Expected range: '...', Actual version: '[MISSING]'
        d.missing = parts.get(1).cloned();
        if let Some(by) = parts.get(3) {
            set_mod(&mut d, find_by_id(idx, by));
            if d.mod_name.is_none() {
                d.mod_name = Some(by.clone());
            }
        }
        d.title = match (&d.mod_name, &d.missing) {
            (Some(m), Some(x)) => format!("A «{m}» le falta otro mod que necesita: {x}."),
            _ => "Faltan mods que otros mods necesitan.".into(),
        };
        d.advice = vec![match &d.missing {
            Some(x) => format!("Busca «{x}» en la pestaña Mods e instala la versión que pide, o quita el mod que lo necesita."),
            None => "Instala los mods que faltan, o quita el que los pide.".into(),
        }];
    } else if has("net/minecraft/client") || has("invalid dist DEDICATED_SERVER") || has("Environment type CLIENT") || has("Cannot load class net.minecraft.client") {
        d.kind = "client_only".into();
        d.title = "Hay un mod que solo funciona en el juego, no en un servidor.".into();
        d.evidence = grab(&|l| l.contains("net/minecraft/client") || l.contains("DEDICATED_SERVER") || l.contains("CLIENT") || l.contains("Mixin apply"), 4);
        let mixin_mod = lines.iter().find_map(|l| l.split("Mixin apply for mod ").nth(1).and_then(|r| r.split_whitespace().next()));
        let m = mixin_mod.and_then(|id| find_by_id(idx, id)).or_else(|| from_stack(idx, &lines));
        set_mod(&mut d, m);
        d.advice = vec![
            "Quítalo del servidor (botón de abajo). Tus amigos pueden seguir teniéndolo en su juego.".into(),
            "Suelen ser minimapas, shaders, menús o mods de rendimiento gráfico.".into(),
        ];
    } else if has("Duplicate mods") || has("duplicate mods") || has("Found duplicate") {
        d.kind = "duplicate".into();
        d.title = "Hay un mod repetido (dos versiones del mismo).".into();
        d.evidence = grab(&|l| l.to_lowercase().contains("duplicate"), 4);
        d.advice = vec!["Mira en la pestaña Mods y borra la versión más vieja del mod repetido.".into()];
    } else if let Some(id) = lines.iter().find_map(|l| {
        l.split("Mixin apply for mod ").nth(1).or_else(|| l.split("from mod ").nth(1)).and_then(|r| r.split_whitespace().next())
    }) {
        d.kind = "mixin".into();
        let m = find_by_id(idx, id);
        set_mod(&mut d, m);
        if d.mod_name.is_none() {
            d.mod_name = Some(id.trim_matches(['\'', ':', ']']).to_string());
        }
        d.title = format!("El mod «{}» no es compatible con esta versión o con otro mod.", d.mod_name.clone().unwrap_or_default());
        d.evidence = grab(&|l| l.contains("Mixin") || l.contains("from mod"), 4);
        d.advice = vec![
            "Actualízalo desde la pestaña Mods (botón «Buscar actualizaciones»).".into(),
            "Si sigue fallando, desactívalo con el botón de abajo y prueba sin él.".into(),
        ];
    } else if has("Failed to load level") || has("Exception reading") && has("level.dat") || has("Couldn't load chunk") || has("Chunk file at") && has("is in the wrong location") {
        d.kind = "world".into();
        d.title = "El mundo tiene datos dañados.".into();
        d.evidence = grab(&|l| l.contains("level") || l.contains("chunk") || l.contains("Chunk"), 4);
        d.advice = vec![
            "Restaura la última copia buena desde la pestaña Copias.".into(),
            "Si pasó tras quitar un mod, vuelve a ponerlo: el mundo puede tener bloques de ese mod.".into(),
        ];
    } else {
        // Error genérico: descripción + excepción + mod de la traza.
        let desc = lines.iter().find_map(|l| l.strip_prefix("Description: ")).map(|s| s.trim().to_string());
        let exc = lines
            .iter()
            .find(|l| {
                let t = l.trim_start();
                (t.contains("Exception") || t.contains("Error:")) && !t.starts_with("at ") && !t.starts_with("//")
            })
            .map(|l| l.trim().chars().take(240).collect::<String>());
        // Forge/NeoForge lo señalan directamente.
        let suspected = lines.iter().position(|l| l.contains("Suspected Mod")).and_then(|i| {
            let same = lines[i].split(':').nth(1).map(str::trim).filter(|s| !s.is_empty() && *s != "NONE");
            same.map(String::from).or_else(|| lines.get(i + 1).map(|n| n.trim().to_string()))
        });
        let m = suspected
            .as_ref()
            .and_then(|s| {
                let id = s.split('(').nth(1).and_then(|r| r.split(')').next()).unwrap_or(s.as_str());
                find_by_id(idx, id).or_else(|| find_by_id(idx, s.split(" (").next().unwrap_or(s)))
            })
            .or_else(|| from_stack(idx, &lines));
        set_mod(&mut d, m);
        d.title = match &d.mod_name {
            Some(n) => format!("El servidor se cayó por un error en el mod «{n}»."),
            None => "El servidor se cayó por un error.".into(),
        };
        d.detail = [desc, exc].into_iter().flatten().collect::<Vec<_>>().join(" — ");
        d.evidence = grab(&|l| l.contains("Exception") || l.contains("Description:") || l.contains("Suspected"), 4);
        d.advice = if d.mod_name.is_some() {
            vec![
                "Mira si tiene actualización en la pestaña Mods.".into(),
                "Si vuelve a pasar, desactívalo con el botón de abajo y prueba sin él.".into(),
            ]
        } else {
            vec![
                "Si acabas de añadir o actualizar algún mod, prueba a quitarlo.".into(),
                "En la pestaña Registros tienes el informe completo.".into(),
            ]
        };
    }
    d.time = chrono::Local::now().timestamp_millis();
    d
}

/// Diagnostica la última caída. `report`: un informe concreto (o el más reciente).
pub fn run(srv: &Server, report: Option<&Path>, since: Option<std::time::SystemTime>) -> Option<Diagnosis> {
    let report = report.map(PathBuf::from).or_else(|| recent_report(&srv.dir, Duration::from_secs(240), since));
    let mut text = report.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    text.push('\n');
    let backlog = srv.backlog();
    // Solo lo de la última vez que se encendió.
    let from = backlog.iter().rposition(|l| l.contains("[JKHostMC] Iniciando:")).unwrap_or(0);
    let tail: Vec<&String> = backlog[from..].iter().rev().take(600).collect();
    for l in tail.into_iter().rev() {
        text.push_str(l);
        text.push('\n');
    }
    if text.trim().is_empty() {
        return None;
    }
    let idx = index(srv);
    let mut d = analyze(&text, &idx, srv.meta().ram_mb);
    d.report = report.and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
    let _ = std::fs::write(srv.dir.join(FILE), serde_json::to_string_pretty(&d).unwrap_or_default());
    Some(d)
}

pub fn last(srv: &Server) -> Option<Diagnosis> {
    serde_json::from_str(&std::fs::read_to_string(srv.dir.join(FILE)).ok()?).ok()
}

pub fn forget(srv: &Server) {
    let _ = std::fs::remove_file(srv.dir.join(FILE));
}

/// Aparta un mod a mods-desactivados (o lo devuelve).
pub fn set_enabled(srv: &Server, file: &str, enable: bool) -> anyhow::Result<()> {
    if !crate::util::safe_file_name(file) || !file.ends_with(".jar") {
        anyhow::bail!("Archivo no válido");
    }
    if srv.status() != crate::runtime::Status::Stopped {
        anyhow::bail!("Detén el servidor antes: Windows no deja mover un mod en uso");
    }
    let on = mods_folder(srv).join(file);
    let off_dir = srv.dir.join("mods-desactivados");
    let off = off_dir.join(file);
    if enable {
        std::fs::rename(&off, &on)?;
        srv.log(format!("[JKHostMC] Mod reactivado: {file}"));
    } else {
        std::fs::create_dir_all(&off_dir)?;
        std::fs::rename(&on, &off)?;
        srv.log(format!("[JKHostMC] Mod desactivado (apartado en mods-desactivados): {file}"));
    }
    Ok(())
}

pub fn disabled(srv: &Server) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(srv.dir.join("mods-desactivados"))
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.ends_with(".jar")).collect())
        .unwrap_or_default();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    fn idx() -> Vec<ModInfo> {
        vec![
            ModInfo { file: "sodium-0.5.jar".into(), id: Some("sodium".into()), name: "Sodium".into(), prefixes: vec!["me/jellysquid/mods".into()] },
            ModInfo { file: "create-0.5.jar".into(), id: Some("create".into()), name: "Create".into(), prefixes: vec!["com/simibubi/create".into()] },
        ]
    }
    #[test]
    fn dependencias_fabric() {
        let t = "[main/ERROR]: Incompatible mods found!\n - Mod 'Sodium' (sodium) 0.5.8 requires any version of fabric-api, which is missing!\n";
        let d = analyze(t, &idx(), 4096);
        assert_eq!(d.kind, "deps");
        assert_eq!(d.mod_name.as_deref(), Some("Sodium"));
        assert_eq!(d.missing.as_deref(), Some("fabric-api"));
        assert!(d.retry_useless());
    }
    #[test]
    fn dependencias_forge() {
        let t = "Missing or unsupported mandatory dependencies:\n\tMod ID: 'flywheel', Requested by: 'create', Expected range: '[0.6,)', Actual version: '[MISSING]'\n";
        let d = analyze(t, &idx(), 4096);
        assert_eq!(d.mod_name.as_deref(), Some("Create"));
        assert_eq!(d.missing.as_deref(), Some("flywheel"));
    }
    #[test]
    fn traza_con_mod() {
        let t = "Description: Ticking entity\n\njava.lang.NullPointerException: x\n\tat java.base/java.util.Objects.requireNonNull(Objects.java:1)\n\tat TRANSFORMER/create@0.5/com.simibubi.create.content.Foo.tick(Foo.java:10)\n\tat net.minecraft.server.Level.tick(Level.java:1)\n";
        let d = analyze(t, &idx(), 4096);
        assert_eq!(d.kind, "error");
        assert_eq!(d.mod_file.as_deref(), Some("create-0.5.jar"));
        assert!(d.detail.contains("Ticking entity"));
    }
    #[test]
    fn solo_cliente_y_memoria() {
        let t = "java.lang.RuntimeException: Attempted to load class net/minecraft/client/Minecraft for invalid dist DEDICATED_SERVER\n\tat me.jellysquid.mods.sodium.Client.init(Client.java:1)\n";
        let d = analyze(t, &idx(), 4096);
        assert_eq!(d.kind, "client_only");
        assert_eq!(d.mod_name.as_deref(), Some("Sodium"));
        let d = analyze("Exception in thread \"Server thread\" java.lang.OutOfMemoryError: Java heap space", &idx(), 2048);
        assert_eq!(d.kind, "memory");
    }
}
