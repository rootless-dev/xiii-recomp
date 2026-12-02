//! Log files of games started from their app bundle.
//!
//! Each start writes a fresh `<stem>.log`; the logs of earlier starts are
//! kept as `<stem>.1.log` (the previous one), `<stem>.2.log` and so on, up
//! to a fixed number of files, so the directory never grows without bound.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Log files kept per stem, the current one included.
pub const KEPT_LOGS: usize = 3;

/// The path of log number `index` (0 is the current one).
pub fn log_path(dir: &Path, stem: &str, index: usize) -> PathBuf {
    if index == 0 { dir.join(format!("{stem}.log")) } else { dir.join(format!("{stem}.{index}.log")) }
}

/// Shifts the existing logs of `stem` down by one, dropping the oldest so
/// that at most `keep` remain with the new one, and creates the new log.
pub fn start_log(dir: &Path, stem: &str, keep: usize) -> io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(dir)?;
    let keep = keep.max(1);
    let oldest = log_path(dir, stem, keep - 1);
    match std::fs::remove_file(&oldest) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    for index in (0..keep - 1).rev() {
        let from = log_path(dir, stem, index);
        if from.exists() {
            std::fs::rename(&from, log_path(dir, stem, index + 1))?;
        }
    }
    let path = log_path(dir, stem, 0);
    let file = File::create(&path)?;
    Ok((path, file))
}

/// The last `max_bytes` of a file (or less, starting at a line boundary),
/// as text.
pub fn tail(path: &Path, max_bytes: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let text = match (start > 0, text.find('\n')) {
        (true, Some(newline)) => &text[newline + 1..],
        _ => &text[..],
    };
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xiii-logs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn each_start_keeps_the_previous_logs_up_to_the_limit() {
        let dir = scratch("rotate");
        for run in 1..=5 {
            let (path, mut file) = start_log(&dir, "XIII", 3).unwrap();
            assert_eq!(path, dir.join("XIII.log"));
            io::Write::write_all(&mut file, format!("run {run}").as_bytes()).unwrap();
        }
        assert_eq!(read(&dir.join("XIII.log")), "run 5");
        assert_eq!(read(&dir.join("XIII.1.log")), "run 4");
        assert_eq!(read(&dir.join("XIII.2.log")), "run 3");
        assert!(!dir.join("XIII.3.log").exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_single_kept_log_is_replaced() {
        let dir = scratch("single");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("XIII.log"), "old").unwrap();
        let (path, _) = start_log(&dir, "XIII", 1).unwrap();
        assert_eq!(read(&path), "");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tail_starts_at_a_line_boundary() {
        let dir = scratch("tail");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("XIII.log");
        std::fs::write(&path, "first line\nsecond line\nthird line\n").unwrap();
        assert_eq!(tail(&path, 15).unwrap(), "third line\n");
        assert_eq!(tail(&path, 1000).unwrap(), "first line\nsecond line\nthird line\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
