// Copyright (C) 2026 the Kelvaroq contributors.
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) const STALL_MS: u64 = 120_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) driver: String,
    pub(crate) kind: String,
    pub(crate) code: u32,
    pub(crate) time: u64,
    pub(crate) injected: bool,
    pub(crate) shaders: String,
}

fn word(text: &str) -> bool {
    !text.is_empty() && !text.contains(char::is_whitespace)
}

impl Entry {
    pub(crate) fn line(&self) -> String {
        let shaders: String = self
            .shaders
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        format!(
            "{} {} {} {:08x} {} {} {}",
            self.name,
            self.driver,
            self.kind,
            self.code,
            self.time,
            if self.injected { "injected" } else { "fault" },
            shaders.trim()
        )
    }

    pub(crate) fn parse(line: &str) -> Option<Entry> {
        let mut parts = line.trim_end_matches(['\r', '\n']).splitn(7, ' ');
        let name = parts.next()?;
        let driver = parts.next()?;
        let kind = parts.next()?;
        let code = u32::from_str_radix(parts.next()?, 16).ok()?;
        let time = parts.next()?.parse().ok()?;
        let injected = match parts.next()? {
            "fault" => false,
            "injected" => true,
            _ => return None,
        };
        let shaders = parts.next().unwrap_or("");
        let named = name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit());
        (named && word(driver) && word(kind)).then(|| Entry {
            name: name.to_owned(),
            driver: driver.to_owned(),
            kind: kind.to_owned(),
            code,
            time,
            injected,
            shaders: shaders.to_owned(),
        })
    }

    pub(crate) fn holds(&self, driver: &str, injecting: bool) -> bool {
        self.driver == driver && (!self.injected || injecting)
    }
}

pub(crate) struct List {
    path: Option<PathBuf>,
    driver: String,
    injecting: bool,
    names: HashSet<String>,
}

impl List {
    pub(crate) fn load(path: Option<PathBuf>, driver: &str, injecting: bool) -> List {
        let text = path
            .as_deref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default();
        let names = text
            .lines()
            .filter_map(Entry::parse)
            .filter(|e| e.holds(driver, injecting))
            .map(|e| e.name)
            .collect();
        List {
            path,
            driver: driver.to_owned(),
            injecting,
            names,
        }
    }

    pub(crate) fn driver(&self) -> &str {
        &self.driver
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn holds(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(crate) fn add(&mut self, entry: &Entry) -> std::io::Result<()> {
        if entry.holds(&self.driver, self.injecting) {
            self.names.insert(entry.name.clone());
        }
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(format!("{}\n", entry.line()).as_bytes())?;
        file.flush()
    }
}

pub(crate) fn stuck(ms: u64) -> bool {
    ms >= STALL_MS
}

pub(crate) fn fault_words(code: u32, at: &str, access: u64, address: u64) -> String {
    let what = match code {
        0xC000_0005 => "access violation",
        0xC000_0006 => "in-page error",
        0xC000_001D => "illegal instruction",
        0xC000_0096 => "privileged instruction",
        0xC000_0094 => "integer division by zero",
        0xC000_0095 => "integer overflow",
        0x8000_0002 => "misaligned access",
        0xC000_008C => "array bound exceeded",
        _ => "exception",
    };
    let access = match (code, access) {
        (0xC000_0005 | 0xC000_0006, 1) => format!(", writing {address:#x}"),
        (0xC000_0005 | 0xC000_0006, 8) => format!(", executing {address:#x}"),
        (0xC000_0005 | 0xC000_0006, _) => format!(", reading {address:#x}"),
        _ => String::new(),
    };
    format!("{what} {code:#010x} at {at}{access}")
}

pub(crate) fn settle(in_flight: &[String], suspects: &HashSet<String>) -> (Vec<String>, HashSet<String>) {
    let mut confirmed = Vec::new();
    let mut after = suspects.clone();
    for name in in_flight {
        if suspects.contains(name) {
            confirmed.push(name.clone());
            after.remove(name);
        } else {
            after.insert(name.clone());
        }
    }
    confirmed.sort();
    confirmed.dedup();
    (confirmed, after)
}

pub(crate) fn clears_suspect(removed: bool) -> bool {
    !removed
}

pub(crate) fn in_flight(journal: &str) -> Vec<String> {
    let mut open: Vec<(String, i64)> = Vec::new();
    for line in journal.lines() {
        let line = line.trim();
        let (sign, name) = match line.split_at_checked(1) {
            Some(("+", name)) => (1, name),
            Some(("-", name)) => (-1, name),
            _ => continue,
        };
        if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        match open.iter_mut().find(|(n, _)| n == name) {
            Some(entry) => entry.1 += sign,
            None => open.push((name.to_owned(), sign)),
        }
    }
    open.into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(name, _)| name)
        .collect()
}
