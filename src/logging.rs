//! Best-effort persistent event log shared by the client and relay.
//!
//! Logging must never break a call: every open/write/rotate failure is local
//! to the logger. The file is private (0600) and rotated by size. `RM_DEBUG=1`
//! additionally mirrors records to stderr for interactive troubleshooting.
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_LIMIT: u64 = 2 * 1024 * 1024;
pub const DEFAULT_ROTATIONS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
        }
    }
    pub fn parse(value: &str) -> Option<Level> {
        match value.trim().to_ascii_lowercase().as_str() {
            "error" | "err" | "1" => Some(Level::Error),
            "warn" | "warning" | "2" => Some(Level::Warn),
            "info" | "3" => Some(Level::Info),
            "debug" | "trace" | "4" => Some(Level::Debug),
            _ => None,
        }
    }
}

struct Logger {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    level: Level,
    limit: u64,
    rotations: u32,
    mirror_stderr: bool,
}

static GLOBAL: Mutex<Option<Logger>> = Mutex::new(None);

fn env_debug() -> bool {
    std::env::var("RM_DEBUG").ok().as_deref() == Some("1")
}

fn env_level() -> Level {
    std::env::var("RM_LOG_LEVEL")
        .ok()
        .and_then(|v| Level::parse(&v))
        .unwrap_or(Level::Info)
}

/// Default log path for standalone tools and the relay. The client passes the
/// already-resolved state directory explicitly so tests can stay isolated.
pub fn default_path() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("remember-me"))
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".local/state")
            })
    };
    if std::env::var_os("RM_LOG_FILE").is_some() {
        PathBuf::from(std::env::var_os("RM_LOG_FILE").unwrap())
    } else {
        base.join("remember-me/logs/remember-me.log")
    }
}

/// Initialize (or replace) the global logger. Called once at process start;
/// tests may call it with a temporary path.
pub fn init(path: impl Into<PathBuf>) -> Result<(), String> {
    let path = path.into();
    let logger = Logger::open(path, env_level(), env_debug())?;
    *GLOBAL.lock().unwrap_or_else(|e| e.into_inner()) = Some(logger);
    Ok(())
}

pub fn init_default() {
    let _ = init(default_path());
}

impl Logger {
    fn open(
        path: PathBuf,
        level: Level,
        mirror_stderr: bool,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(parent)
                .map_err(|e| format!("папка логов {}: {e}", parent.display()))?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|e| format!("файл лога {}: {e}", path.display()))?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            file: Some(file),
            size,
            level,
            limit: DEFAULT_LIMIT,
            rotations: DEFAULT_ROTATIONS,
            mirror_stderr,
        })
    }

    fn write_line(&mut self, line: &str) {
        if self.mirror_stderr {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
        if let Err(error) = self.write_file(line) {
            if self.mirror_stderr {
                let _ = writeln!(std::io::stderr(), "[log] {error}");
            }
        }
    }

    fn write_file(&mut self, line: &str) -> std::io::Result<()> {
        let bytes = line.len() as u64 + 1;
        if self.size + bytes > self.limit {
            self.rotate()?;
        }
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        self.size += bytes;
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        if self.rotations > 0 {
            let oldest = rotated_path(&self.path, self.rotations);
            let _ = fs::remove_file(&oldest);
            for index in (1..self.rotations).rev() {
                let from = rotated_path(&self.path, index);
                let to = rotated_path(&self.path, index + 1);
                if from.exists() {
                    let _ = fs::rename(&from, &to);
                }
            }
            if self.path.exists() {
                let _ = fs::rename(&self.path, rotated_path(&self.path, 1));
            }
        } else if self.path.exists() {
            let _ = fs::remove_file(&self.path);
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&self.path)?;
        self.file = Some(file);
        self.size = 0;
        Ok(())
    }
}

fn rotated_path(path: &Path, index: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

/// Escape control characters so a message cannot forge extra log records.
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// UTC timestamp with millisecond precision, no external time crate.
fn timestamp() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn format_record(level: Level, component: &str, message: fmt::Arguments<'_>) -> String {
    format!(
        "{} {} [{}] {}",
        timestamp(),
        level.label(),
        sanitize_component(component),
        message
    )
}

fn sanitize_component(component: &str) -> String {
    let mut out = String::with_capacity(component.len());
    for c in component.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out
}

/// Write a structured event to the persistent log. No-op before `init`.
pub fn event(level: Level, component: &str, message: fmt::Arguments<'_>) {
    let mut guard = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(logger) = guard.as_mut() else {
        return;
    };
    if level > logger.level {
        return;
    }
    let line = format_record(level, component, message);
    logger.write_line(&line);
}

pub fn error(component: &str, message: fmt::Arguments<'_>) {
    event(Level::Error, component, message);
}
pub fn warn(component: &str, message: fmt::Arguments<'_>) {
    event(Level::Warn, component, message);
}
pub fn info(component: &str, message: fmt::Arguments<'_>) {
    event(Level::Info, component, message);
}
pub fn debug(component: &str, message: fmt::Arguments<'_>) {
    event(Level::Debug, component, message);
}

/// Cheap check for hot-path macros before formatting an event.
pub fn debug_enabled() -> bool {
    GLOBAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|logger| logger.level >= Level::Debug)
}

/// `RM_DEBUG=1` stderr mirror, cached once per process.
pub fn debug_mirror() -> bool {
    static MIRROR: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("RM_DEBUG").ok().as_deref() == Some("1"));
    *MIRROR
}

pub fn flush() {
    if let Some(logger) = GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        && let Some(file) = &mut logger.file
    {
        let _ = file.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_format_escapes_controls_and_is_single_line() {
        let text = escape("a\nb\tc\x07d\\e");
        assert_eq!(text, "a\\nb\\tc\\u{7}d\\\\e");
        assert!(!text.contains('\n'));
        assert!(sanitize_component("a b/c").chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        assert!(timestamp().ends_with('Z') && timestamp().len() == 24);
    }

    #[test]
    fn rotation_keeps_bounded_files_and_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.log");
        let mut logger = Logger::open(path.clone(), Level::Debug, false).unwrap();
        logger.limit = 80;
        logger.rotations = 2;
        for i in 0..20 {
            logger.write_line(&format!("line {i:02} abcdefghijklmnopqrstuvwxyz"));
        }
        assert!(path.exists());
        assert!(rotated_path(&path, 1).exists());
        assert!(rotated_path(&path, 2).exists());
        assert!(!rotated_path(&path, 3).exists());
        for p in [&path, &rotated_path(&path, 1), &rotated_path(&path, 2)] {
            assert!(fs::metadata(p).unwrap().len() <= 80 + 40);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn levels_filter_and_missing_file_never_panics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.log");
        let mut logger = Logger::open(path.clone(), Level::Info, false).unwrap();
        assert!(logger.level >= Level::Info);
        logger.level = Level::Warn;
        logger.write_line("kept");
        let _ = logger.file.take();
        logger.write_file("ignored").unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("kept"));
        let reopened = Logger::open(path.to_path_buf(), Level::Info, false);
        assert!(reopened.is_ok());
    }
}
