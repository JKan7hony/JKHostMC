//! Preferencias generales de JKHostMC (no de un servidor concreto).

use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

const FILE: &str = "settings.json";

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Settings {
    /// Al cerrar la ventana, JKHostMC sigue en la bandeja con los servidores encendidos.
    #[serde(default = "yes")]
    pub close_to_tray: bool,
    /// Abrir JKHostMC (minimizado en la bandeja) al iniciar sesión en Windows.
    #[serde(default)]
    pub start_with_windows: bool,
    /// Dirección del túnel de playit.gg para dársela a los amigos.
    #[serde(default)]
    pub tunnel_address: Option<String>,
    /// Abrir el túnel al arrancar JKHostMC.
    #[serde(default)]
    pub tunnel_autostart: bool,
    /// Acceso desde el móvil (red local, con contraseña).
    #[serde(default)]
    pub remote_enabled: bool,
    #[serde(default = "remote_port")]
    pub remote_port: u16,
    #[serde(default)]
    pub remote_hash: Option<String>,
    #[serde(default)]
    pub remote_salt: Option<String>,
}

fn remote_port() -> u16 {
    crate::remote::DEFAULT_PORT
}

impl Default for Settings {
    fn default() -> Self {
        Settings { close_to_tray: true, start_with_windows: false, tunnel_address: None, tunnel_autostart: false, remote_enabled: false, remote_port: remote_port(), remote_hash: None, remote_salt: None }
    }
}

pub fn load(data: &Path) -> Settings {
    let mut s: Settings = std::fs::read_to_string(data.join(FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    // Lo que manda es el registro de Windows (el usuario puede quitarlo desde el Administrador de tareas).
    migrate_autostart();
    s.start_with_windows = autostart_enabled();
    s
}

pub fn save(data: &Path, s: &Settings) -> Result<()> {
    std::fs::create_dir_all(data)?;
    std::fs::write(data.join(FILE), serde_json::to_string_pretty(s)?)?;
    Ok(())
}

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const VALUE: &str = "JKHostMC";
#[cfg(windows)]
const OLD_VALUE: &str = "CuboHost";

/// Si estaba la entrada de inicio con Windows del nombre antiguo, se cambia por la nueva.
#[cfg(windows)]
pub fn migrate_autostart() {
    use winreg::{enums::{HKEY_CURRENT_USER, KEY_ALL_ACCESS}, RegKey};
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_ALL_ACCESS) else { return };
    if key.get_value::<String, _>(OLD_VALUE).is_ok() {
        let _ = key.delete_value(OLD_VALUE);
        let _ = set_autostart(true);
    }
}

#[cfg(not(windows))]
pub fn migrate_autostart() {}

#[cfg(windows)]
pub fn autostart_enabled() -> bool {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|k| k.get_value::<String, _>(VALUE))
        .is_ok()
}

#[cfg(windows)]
pub fn set_autostart(on: bool) -> Result<()> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY)?;
    if on {
        let exe = std::env::current_exe()?;
        key.set_value(VALUE, &format!("\"{}\" --minimized", exe.display()))?;
    } else {
        let _ = key.delete_value(VALUE);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn autostart_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_autostart(_on: bool) -> Result<()> {
    anyhow::bail!("Solo disponible en Windows")
}
