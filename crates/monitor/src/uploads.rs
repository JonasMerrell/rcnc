//! Files uploaded through the monitor page: saved into one folder, nothing more. An upload never loads,
//! runs or replaces anything: a name that is taken gets ` (2)`, ` (3)`… added, so the program open in
//! rcnc (which rcnc reloads when its file changes) can't be swapped from the network. Opening an upload is
//! done at the machine, in rcnc.
//!
//! The body goes to a hidden `.part` file first and is renamed only once every byte is in and synced, so
//! a half-sent file never appears under its name.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};

/// The largest file taken.
pub const MAX_FILE: u64 = 64 << 20;
/// The upload folder is refused more once it holds this much.
pub const MAX_TOTAL: u64 = 2 << 30;
/// What may be uploaded: G-code, setup sheets and drawings, models, text.
pub const EXTENSIONS: &[&str] = &[
    "nc", "tap", "ngc", "gcode", "gc", "cnc", "nc1", "txt", "html", "htm", "pdf", "png", "jpg", "jpeg", "svg", "dxf", "step", "stp", "stl", "3mf", "json", "csv",
];
const MAX_NAME: usize = 120;

/// A file that was uploaded.
#[derive(Debug, Clone, PartialEq)]
pub struct Uploaded {
    /// Its name in the folder (with ` (2)` if the name was taken).
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// The client's address, and the address a proxy says it was for.
    pub from: String,
    pub t: f64,
}

impl Uploaded {
    /// Opened as a program (rather than a sheet or a drawing).
    pub fn is_gcode(&self) -> bool {
        is_gcode(&self.name)
    }
}

pub fn is_gcode(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "nc" | "tap" | "ngc" | "gcode" | "gc" | "cnc" | "nc1" | "txt")
}

/// The upload name as it will be saved, or why it can't be. A name is a plain file name: no folders, no
/// hidden files, no characters Windows refuses, no device names, and one of [`EXTENSIONS`].
pub fn clean_name(raw: &str) -> Result<String, String> {
    let name = raw.trim().trim_end_matches(['.', ' ']);
    if name.is_empty() {
        return Err("the file needs a name".into());
    }
    if name.contains(['/', '\\']) || name == ".." {
        return Err("a file name, not a path".into());
    }
    if name.starts_with('.') {
        return Err("no hidden files".into());
    }
    if let Some(c) = name.chars().find(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')) {
        return Err(format!("{c:?} can't be in a file name"));
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!("the name is longer than {MAX_NAME} characters"));
    }
    let Some((stem, ext)) = name.rsplit_once('.') else { return Err(format!("only these kinds of file: {}", EXTENSIONS.join(", "))) };
    if !EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) {
        return Err(format!(".{ext} files aren't taken; only {}", EXTENSIONS.join(", ")));
    }
    let device = stem.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((device.starts_with("COM") || device.starts_with("LPT")) && device.len() == 4 && device.as_bytes()[3].is_ascii_digit());
    if reserved || stem.trim().is_empty() {
        return Err(format!("{name:?} isn't a name Windows can save"));
    }
    Ok(name.to_string())
}

/// What went wrong with an upload: the HTTP status and a message for the person uploading.
#[derive(Debug, PartialEq)]
pub struct Refused(pub u16, pub String);

/// The upload folder: one save at a time picks a name.
pub struct Folder {
    pub dir: PathBuf,
    naming: Mutex<()>,
    seq: AtomicU64,
}

impl Folder {
    pub fn new(dir: PathBuf) -> Folder {
        // .part files left by a save that was cut off (rcnc closed mid-upload)
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.file_name().to_str().is_some_and(|n| n.starts_with(".upload-") && n.ends_with(".part")) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Folder { dir, naming: Mutex::new(()), seq: AtomicU64::new(0) }
    }

    /// Whether `len` more bytes may come in, before any are read.
    pub fn check(&self, name: &str, len: u64) -> Result<String, Refused> {
        let name = clean_name(name).map_err(|m| Refused(400, m))?;
        if len > MAX_FILE {
            return Err(Refused(413, format!("{name} is {} MB; the most taken is {} MB", len >> 20, MAX_FILE >> 20)));
        }
        if len == 0 {
            return Err(Refused(400, format!("{name} is empty")));
        }
        let used = used(&self.dir);
        if used + len > MAX_TOTAL {
            return Err(Refused(
                507,
                format!("the upload folder holds {} MB already (at most {} MB): delete old uploads from {} on the mill PC", used >> 20, MAX_TOTAL >> 20, self.dir.display()),
            ));
        }
        Ok(name)
    }

    /// Save `len` bytes of `body` as `name`. Nothing appears under the name unless all of it came in.
    pub fn save(&self, name: &str, len: u64, body: &mut dyn Read, from: &str) -> Result<Uploaded, Refused> {
        let name = self.check(name, len)?;
        std::fs::create_dir_all(&self.dir).map_err(|e| Refused(500, format!("can't make the upload folder {}: {e}", self.dir.display())))?;
        let part = self.dir.join(format!(".upload-{}-{}.part", std::process::id(), self.seq.fetch_add(1, Ordering::SeqCst)));
        let written = (|| -> std::io::Result<u64> {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&part)?;
            let n = std::io::copy(&mut body.take(len), &mut f)?;
            f.flush()?;
            f.sync_all()?;
            Ok(n)
        })();
        let fail = |r: Refused| {
            let _ = std::fs::remove_file(&part);
            Err(r)
        };
        match written {
            Ok(n) if n == len => {}
            Ok(n) => return fail(Refused(400, format!("{name}: the upload stopped after {n} of {len} bytes; nothing was saved"))),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                return fail(Refused(408, format!("{name}: the upload stalled; nothing was saved")))
            }
            Err(e) => return fail(Refused(507, format!("{name}: couldn't write it ({e}); nothing was saved"))),
        }
        let _naming = self.naming.lock().unwrap_or_else(|p| p.into_inner());
        let path = free_name(&self.dir, &name);
        if let Err(e) = std::fs::rename(&part, &path) {
            return fail(Refused(500, format!("{name}: couldn't move it into place: {e}")));
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(name);
        Ok(Uploaded { name, path, bytes: len, from: from.to_string(), t: crate::unix_now() })
    }

    /// The uploads, newest first.
    pub fn list(&self) -> Vec<Value> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return vec![] };
        let mut files: Vec<(f64, String, u64)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let m = e.metadata().ok()?;
                (m.is_file() && clean_name(&name).as_deref() == Ok(name.as_str())).then(|| {
                    let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0);
                    (t, name, m.len())
                })
            })
            .collect();
        files.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        files.into_iter().take(500).map(|(t, name, bytes)| json!({"name": name, "bytes": bytes, "t": t, "gcode": is_gcode(&name)})).collect()
    }

    /// An upload's path, if `name` is one.
    pub fn file(&self, name: &str) -> Option<PathBuf> {
        let name = clean_name(name).ok()?;
        let p = self.dir.join(name);
        p.is_file().then_some(p)
    }
}

/// `name`, or `stem (2).ext`, `stem (3).ext`… whichever isn't there yet.
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    (2..)
        .map(|i| dir.join(format!("{stem} ({i}).{ext}")))
        .find(|p| !p.exists())
        .expect("a free name")
}

fn used(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map(|es| es.flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rcnc-upload-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn names() {
        assert_eq!(clean_name(" part 1.nc ").unwrap(), "part 1.nc");
        assert_eq!(clean_name("Bracket.NC").unwrap(), "Bracket.NC");
        assert_eq!(clean_name("sheet.html.").unwrap(), "sheet.html");
        for bad in [
            "", "..", ".nc", "../x.nc", "..\\x.nc", "C:\\x.nc", "/etc/x.nc", "a:b.nc", "x\0.nc", "x\n.nc", "x?.nc", "x.exe", "x.nc.bat", "x", "CON.nc", "com1.nc",
            "lpt9.tap", "nul.txt.nc", " .nc",
        ] {
            assert!(clean_name(bad).is_err(), "{bad:?}");
        }
        assert!(clean_name("console.nc").is_ok() && clean_name("com10.nc").is_ok());
        assert!(clean_name(&format!("{}.nc", "a".repeat(200))).is_err());
        assert!(is_gcode("a.TAP") && !is_gcode("a.html"));
    }

    #[test]
    fn saves_never_replace_and_only_whole_files_appear() {
        let dir = temp("save");
        let f = Folder::new(dir.clone());
        let a = f.save("part.nc", 5, &mut &b"G0 X1"[..], "test").unwrap();
        assert_eq!(a.name, "part.nc");
        let b = f.save("part.nc", 5, &mut &b"G0 X2"[..], "test").unwrap();
        assert_eq!(b.name, "part (2).nc");
        assert_eq!(std::fs::read_to_string(dir.join("part.nc")).unwrap(), "G0 X1");
        assert_eq!(std::fs::read_to_string(dir.join("part (2).nc")).unwrap(), "G0 X2");
        // only part of it came: nothing saved, no .part left
        let r = f.save("short.nc", 100, &mut &b"G0"[..], "test").unwrap_err();
        assert_eq!(r.0, 400);
        assert!(!dir.join("short.nc").exists());
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
        assert_eq!(left.len(), 2, "{left:?}");
        // a body bigger than it said: only what it said is kept
        let c = f.save("more.nc", 3, &mut &b"G0 X3 and more"[..], "test").unwrap();
        assert_eq!(std::fs::read_to_string(&c.path).unwrap(), "G0 ");
        assert_eq!(f.save("big.nc", MAX_FILE + 1, &mut std::io::empty(), "test").unwrap_err().0, 413);
        assert_eq!(f.save("x.exe", 1, &mut &b"x"[..], "test").unwrap_err().0, 400);
        assert_eq!(f.save("empty.nc", 0, &mut std::io::empty(), "test").unwrap_err().0, 400);
        let names: Vec<String> = f.list().iter().map(|v| v["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names.len(), 3);
        assert!(f.file("part.nc").is_some() && f.file("../part.nc").is_none() && f.file("nope.nc").is_none());
        // a cut-off .part from before is cleared when the folder is opened again
        std::fs::write(dir.join(".upload-1-1.part"), "half").unwrap();
        let _ = Folder::new(dir.clone());
        assert!(!dir.join(".upload-1-1.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
