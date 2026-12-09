//! vdpau — VDPAU driver registry, wrapper config, and backend dispatch.
//!
//! Models libvdpau's driver discovery: `libvdpau_<driver>.so` in the
//! multiarch lib dirs plus the Mesa VDPAU drivers under
//! `/usr/lib/<triplet>/dri/`, `vdpau_wrapper.cfg` driver selection,
//! and `VDPAU_DRIVER`/`VDPAU_DRIVER_DIR` env overrides.
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- VDPAU driver model ----------

/// A discovered VDPAU driver backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdpauDriver {
    /// Driver name (`nvidia`, `radeonsi`, `nouveau`, `va_gl`, ...).
    pub name: String,
    /// Path to the backend `.so` or Mesa `dri` driver dir entry.
    pub path: PathBuf,
    /// `libvdpau_` wrapper backend vs Mesa `dri` driver.
    pub kind: DriverKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverKind {
    /// `libvdpau_<name>.so` in a lib dir.
    Wrapper,
    /// Mesa VDPAU driver under `dri/` (e.g. `radeonsi_drv_video.so`).
    Mesa,
}

/// libvdpau driver search dirs in resolution order.
pub const LIB_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/lib",
    "/usr/local/lib",
];

/// Mesa `dri` driver dirs.
pub const DRI_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu/dri",
    "/usr/lib/aarch64-linux-gnu/dri",
    "/usr/lib/dri",
];

/// `VDPAU_DRIVER` env forces a single driver; `VDPAU_DRIVER_DIR`
/// overrides the search path.
pub fn env_driver() -> Option<String> {
    std::env::var("VDPAU_DRIVER").ok().filter(|s| !s.is_empty())
}
pub fn env_driver_dir() -> Option<PathBuf> {
    std::env::var("VDPAU_DRIVER_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Scan lib dirs for `libvdpau_*.so*` wrapper backends.
pub fn scan_wrapper_dirs(dirs: &[&str]) -> Vec<VdpauDriver> {
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = name
                .strip_prefix("libvdpau_")
                .and_then(|s| s.strip_suffix(".so"))
            {
                // also match versioned .so.N
                let driver = rest.split('.').next().unwrap_or(rest).to_string();
                out.push(VdpauDriver {
                    name: driver,
                    path: e.path(),
                    kind: DriverKind::Wrapper,
                });
            } else if name.starts_with("libvdpau_") && name.contains(".so.") {
                let driver = name
                    .trim_start_matches("libvdpau_")
                    .split('.')
                    .next()
                    .unwrap_or("")
                    .to_string();
                out.push(VdpauDriver {
                    name: driver,
                    path: e.path(),
                    kind: DriverKind::Wrapper,
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name && a.path == b.path);
    out
}

/// Scan Mesa `dri` dirs for `*_drv_video.so` VDPAU drivers.
pub fn scan_mesa_dirs(dirs: &[&str]) -> Vec<VdpauDriver> {
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(driver) = name
                .strip_suffix("_drv_video.so")
                .or_else(|| name.strip_suffix("_drv_video.so.1"))
            {
                out.push(VdpauDriver {
                    name: driver.to_string(),
                    path: e.path(),
                    kind: DriverKind::Mesa,
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name && a.path == b.path);
    out
}

/// All discoverable drivers (wrapper + Mesa).
pub fn discover() -> Vec<VdpauDriver> {
    let mut out = scan_wrapper_dirs(LIB_DIRS);
    out.extend(scan_mesa_dirs(DRI_DIRS));
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.path.cmp(&b.path)));
    out
}

/// Effective driver selection: `VDPAU_DRIVER` env > wrapper config >
/// first discovered.
pub fn select_driver(drivers: &[VdpauDriver], cfg: &WrapperConfig) -> Option<String> {
    if let Some(d) = env_driver() {
        return Some(d);
    }
    if let Some(d) = cfg.driver.as_deref() {
        return Some(d.to_string());
    }
    drivers.first().map(|d| d.name.clone())
}

/// `vdpau_wrapper.cfg` model — key=value lines, `#` comments.
#[derive(Debug, Default, Clone)]
pub struct WrapperConfig {
    /// `driver=` selection.
    pub driver: Option<String>,
    /// `enable_debug=` / other flags preserved verbatim.
    pub flags: BTreeMap<String, String>,
}

impl WrapperConfig {
    pub fn parse(text: &str) -> Self {
        let mut cfg = WrapperConfig::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let (k, v) = (k.trim(), v.trim());
                if k == "driver" {
                    cfg.driver = Some(v.to_string());
                } else {
                    cfg.flags.insert(k.to_string(), v.to_string());
                }
            }
        }
        cfg
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        if let Some(d) = &self.driver {
            out.push_str(&format!("driver={d}\n"));
        }
        for (k, v) in &self.flags {
            out.push_str(&format!("{k}={v}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapper_scan_finds_libvdpau() {
        let dir = std::env::temp_dir().join(format!("vdpau-w-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("libvdpau_radeonsi.so.1"), b"x").unwrap();
        std::fs::write(dir.join("libvdpau_nvidia.so"), b"x").unwrap();
        std::fs::write(dir.join("libvdpau_foo.so.1.2"), b"x").unwrap();
        std::fs::write(dir.join("libGL.so.1"), b"x").unwrap(); // not vdpau
        let drivers = scan_wrapper_dirs(&[dir.to_str().unwrap()]);
        let names: Vec<_> = drivers.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"radeonsi"));
        assert!(names.contains(&"nvidia"));
        assert!(names.contains(&"foo"));
        assert_eq!(drivers.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mesa_scan_finds_drv_video() {
        let dir = std::env::temp_dir().join(format!("vdpau-m-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("radeonsi_drv_video.so"), b"x").unwrap();
        std::fs::write(dir.join("iHD_drv_video.so"), b"x").unwrap();
        std::fs::write(dir.join("swrast_dri.so"), b"x").unwrap(); // not video
        let drivers = scan_mesa_dirs(&[dir.to_str().unwrap()]);
        let names: Vec<_> = drivers.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["iHD", "radeonsi"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrapper_config_roundtrip() {
        let cfg = WrapperConfig::parse("# comment\ndriver=nvidia\nenable_debug=1\n");
        assert_eq!(cfg.driver.as_deref(), Some("nvidia"));
        assert_eq!(cfg.flags.get("enable_debug").unwrap(), "1");
        let text = cfg.render();
        let cfg2 = WrapperConfig::parse(&text);
        assert_eq!(cfg2.driver, cfg.driver);
    }

    #[test]
    fn driver_selection_order() {
        let drivers = vec![
            VdpauDriver {
                name: "radeonsi".into(),
                path: PathBuf::from("/x"),
                kind: DriverKind::Mesa,
            },
            VdpauDriver {
                name: "nvidia".into(),
                path: PathBuf::from("/y"),
                kind: DriverKind::Wrapper,
            },
        ];
        // no env, no cfg → first discovered
        let mut cfg = WrapperConfig::default();
        // env may be set on host; test cfg path only when env absent
        if env_driver().is_none() {
            assert_eq!(select_driver(&drivers, &cfg).as_deref(), Some("radeonsi"));
            cfg.driver = Some("nvidia".into());
            assert_eq!(select_driver(&drivers, &cfg).as_deref(), Some("nvidia"));
        }
    }
}
