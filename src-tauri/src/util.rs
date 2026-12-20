use std::{
    collections::HashMap,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

/// Caché en memoria de respuestas de las APIs (10 minutos).
pub struct Cache(Mutex<HashMap<String, (Instant, String)>>);

impl Cache {
    pub fn new() -> Self {
        Cache(Mutex::new(HashMap::new()))
    }

    pub async fn text(&self, http: &reqwest::Client, url: &str) -> Result<String> {
        if let Some((t, v)) = self.0.lock().unwrap().get(url) {
            if t.elapsed() < Duration::from_secs(600) {
                return Ok(v.clone());
            }
        }
        let r = http
            .get(url)
            .send()
            .await
            .with_context(|| format!("No se pudo conectar a {url}"))?;
        if !r.status().is_success() {
            bail!("{url} respondió {}", r.status());
        }
        let v = r.text().await?;
        self.0
            .lock()
            .unwrap()
            .insert(url.to_string(), (Instant::now(), v.clone()));
        Ok(v)
    }

    pub async fn json(&self, http: &reqwest::Client, url: &str) -> Result<serde_json::Value> {
        let t = self.text(http, url).await?;
        serde_json::from_str(&t).with_context(|| format!("Respuesta no válida de {url}"))
    }
}

/// Descarga un archivo mostrando el progreso cada 10 %.
pub async fn download<F: Fn(String) + Sync>(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    log: &F,
) -> Result<()> {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    log(format!("Descargando {name}…"));
    let r = http
        .get(url)
        .send()
        .await
        .with_context(|| format!("No se pudo descargar {url}"))?;
    if !r.status().is_success() {
        bail!("La descarga de {name} falló ({})", r.status());
    }
    let total = r.content_length();
    let part = dest.with_file_name(format!("{name}.part"));
    let mut f = tokio::fs::File::create(&part).await?;
    let mut stream = r.bytes_stream();
    let (mut got, mut next) = (0u64, 10u64);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("Se cortó la descarga de {name}"))?;
        f.write_all(&chunk).await?;
        got += chunk.len() as u64;
        if let Some(t) = total.filter(|t| *t > 0) {
            let pct = got * 100 / t;
            if pct >= next {
                log(format!("  {name}: {pct}% ({} MB)", got / 1_048_576));
                next = pct / 10 * 10 + 10;
            }
        }
    }
    f.flush().await?;
    drop(f);
    tokio::fs::rename(&part, dest).await?;
    Ok(())
}

/// Clave para ordenar versiones de forma "natural" (1.10 > 1.9).
pub fn natural_key(s: &str) -> Vec<u64> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .map(|x| x.parse().unwrap_or(0))
        .collect()
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().to_lowercase().chars() {
        let c = match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            c => c,
        };
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "servidor".into()
    } else {
        out
    }
}

/// Quita los códigos de color ANSI de la salida de la consola.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Nombre de archivo seguro (sin rutas).
pub fn safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\', ':'])
        && !name.contains("..")
        && name.len() < 200
}

/// Hace que los procesos de Java se cierren si el panel se cierra de golpe.
#[cfg(windows)]
pub mod job {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::*;

    static JOB: OnceLock<usize> = OnceLock::new();

    fn job() -> usize {
        *JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            h as usize
        })
    }

    pub fn adopt(child: &tokio::process::Child) {
        if let Some(h) = child.raw_handle() {
            unsafe {
                AssignProcessToJobObject(job() as _, h as _);
            }
        }
    }
}

#[cfg(not(windows))]
pub mod job {
    pub fn adopt(_child: &tokio::process::Child) {}
}
