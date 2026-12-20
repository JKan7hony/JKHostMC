//! Lectura y escritura de server.properties conservando el orden y los comentarios.

use std::{collections::BTreeMap, path::Path};

use anyhow::Result;

fn unescape(v: &str) -> String {
    let mut out = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('u') => {
                let hex: String = it.by_ref().take(4).collect();
                if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                }
            }
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

fn escape(v: &str) -> String {
    let mut out = String::new();
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ':' => out.push_str("\\:"),
            '=' => out.push_str("\\="),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", u));
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn split_line(line: &str) -> Option<(String, String)> {
    let t = line.trim_start();
    if t.is_empty() || t.starts_with('#') || t.starts_with('!') {
        return None;
    }
    let idx = t.find(['=', ':'])?;
    Some((t[..idx].trim().to_string(), unescape(t[idx + 1..].trim_start())))
}

pub fn read(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(split_line)
        .collect()
}

/// Cambia (o añade) las claves indicadas sin tocar el resto del archivo.
pub fn update(path: &Path, changes: &BTreeMap<String, String>) -> Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut pending = changes.clone();
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| match split_line(line) {
            Some((k, _)) => match pending.remove(&k) {
                Some(v) => format!("{k}={}", escape(&v)),
                None => line.to_string(),
            },
            None => line.to_string(),
        })
        .collect();
    for (k, v) in pending {
        lines.push(format!("{k}={}", escape(&v)));
    }
    std::fs::write(path, lines.join("\n") + "\n")?;
    Ok(())
}
