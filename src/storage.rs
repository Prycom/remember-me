//! Persistent history lives in platform state storage, never beside settings.
use std::{
    io,
    path::{Path, PathBuf},
};

#[cfg(not(test))]
pub fn logs_directory() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::config::home_directory().join("AppData/Local"))
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::config::home_directory().join(".local/state"))
    };
    base.join("remember-me/logs")
}

#[cfg(test)]
pub fn logs_directory() -> PathBuf {
    crate::config::test_storage_directory().join("logs")
}

pub fn recent_rooms_path() -> PathBuf {
    logs_directory().join("rooms.log")
}

pub fn load_recent_rooms(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .into_iter()
        .flat_map(|body| {
            body.lines()
                .map(str::trim)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|room| !room.is_empty() && !room.chars().any(char::is_control))
        .take(20)
        .collect()
}

pub fn save_recent_rooms(path: &Path, rooms: &[String]) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("нет папки истории комнат"))?;
    private_directory(directory)?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let mut body = rooms.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    io::Write::write_all(&mut file, body.as_bytes())
}

/// Long chat messages are persisted as private text files so the sender can
/// reopen them from history after the call ends.
pub fn message_files_directory() -> PathBuf {
    logs_directory()
        .parent()
        .map(|base| base.join("attachments/messages"))
        .unwrap_or_else(|| logs_directory().join("messages"))
}

const MESSAGE_FILES_KEEP: usize = 100;

pub fn save_long_message(text: &str) -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let directory = message_files_directory();
    private_directory(&directory)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    for _ in 0..100 {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!("message-{stamp}-{sequence:04}.txt"));
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                io::Write::write_all(&mut file, text.as_bytes())?;
                io::Write::flush(&mut file)?;
                prune_message_files(&directory);
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("не удалось создать файл сообщения"))
}

fn prune_message_files(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && entry.file_name().to_string_lossy().starts_with("message-")
                && entry.file_name().to_string_lossy().ends_with(".txt")
        })
        .map(|entry| entry.path())
        .collect();
    files.sort();
    if files.len() > MESSAGE_FILES_KEEP {
        for path in &files[..files.len() - MESSAGE_FILES_KEEP] {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub fn log_options() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

pub fn initialize() -> io::Result<()> {
    let config = crate::config::Config::path();
    let directory = config
        .parent()
        .ok_or_else(|| io::Error::other("нет папки настроек"))?;
    migrate(directory, &logs_directory())
}

fn move_file(source: &Path, target: &Path, replacements: Option<(&Path, &Path)>) -> io::Result<()> {
    use io::Write;
    // Publish a fully written copy atomically, without overwriting a destination.
    // Only then remove the original. Cross-filesystem moves work as well.
    let mut output = tempfile::NamedTempFile::new_in(target.parent().unwrap())?;
    if let Some((old, new)) = replacements {
        let bytes = std::fs::read(source)?;
        match String::from_utf8(bytes) {
            Ok(mut body) => {
                // Paths inside TOML inside an escaped chat record may have one,
                // two or four backslashes. Replace the most escaped form first.
                for level in [4, 2, 1] {
                    let old = old.to_string_lossy().replace('\\', &"\\".repeat(level));
                    let new = new.to_string_lossy().replace('\\', &"\\".repeat(level));
                    body = body.replace(&old, &new);
                }
                output.write_all(body.as_bytes())?;
            }
            Err(error) => output.write_all(&error.into_bytes())?,
        }
    } else {
        io::copy(&mut std::fs::File::open(source)?, &mut output)?;
    }
    output.as_file().sync_all()?;
    output.persist_noclobber(target).map_err(|e| e.error)?;
    std::fs::remove_file(source)
}

fn migrate(config: &Path, logs: &Path) -> io::Result<()> {
    if !config.is_dir() {
        return Ok(());
    }
    private_directory(logs)?;
    // Keep old pasted attachments with their history. Newly pasted images are
    // temporary; these earlier persistent copies may be the user's only copy.
    let clipboard = config.join("clipboard");
    let archive = logs.parent().unwrap().join("attachments");
    if clipboard.is_dir() {
        private_directory(&archive)?;
        for entry in std::fs::read_dir(&clipboard)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                let target = archive.join(entry.file_name());
                if !target.exists() {
                    move_file(&entry.path(), &target, None)?;
                }
            }
        }
        // Only remove an empty directory. Unknown files are never discarded.
        let _ = std::fs::remove_dir(&clipboard);
    }
    for entry in std::fs::read_dir(config)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() || entry.path().extension().is_none_or(|e| e != "log") {
            continue;
        }
        let target = logs.join(entry.file_name());
        if target.exists() {
            // Preserve both versions when state storage already has this log.
            let alternate = logs.join(format!("legacy-{}", entry.file_name().to_string_lossy()));
            if !alternate.exists() {
                move_file(&entry.path(), &alternate, Some((&clipboard, &archive)))?;
            }
        } else {
            move_file(&entry.path(), &target, Some((&clipboard, &archive)))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_preserves_history_and_attachments_and_is_repeatable() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let logs = root.path().join("state/logs");
        private_directory(&config.join("clipboard")).unwrap();
        let old_image = config.join("clipboard/clipboard-old.png");
        std::fs::write(&old_image, b"existing attachment").unwrap();
        std::fs::write(config.join("config.toml"), "name = 'user'").unwrap();
        std::fs::write(
            config.join("chat-peer.log"),
            old_image.to_string_lossy().as_bytes(),
        )
        .unwrap();
        migrate(&config, &logs).unwrap();
        migrate(&config, &logs).unwrap();
        assert!(config.join("config.toml").exists());
        assert!(!config.join("chat-peer.log").exists());
        assert!(!config.join("clipboard").exists());
        assert_eq!(
            std::fs::read(root.path().join("state/attachments/clipboard-old.png")).unwrap(),
            b"existing attachment"
        );
        assert!(
            std::fs::read_to_string(logs.join("chat-peer.log"))
                .unwrap()
                .contains("attachments")
        );
        std::fs::write(config.join("chat-peer.log"), "another history").unwrap();
        migrate(&config, &logs).unwrap();
        assert_eq!(
            std::fs::read_to_string(logs.join("legacy-chat-peer.log")).unwrap(),
            "another history"
        );
        assert_ne!(
            std::fs::read_to_string(logs.join("chat-peer.log")).unwrap(),
            "another history"
        );
    }

    #[test]
    fn recent_rooms_roundtrip_and_ignore_malformed_lines() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state/logs/rooms.log");
        let rooms = vec![
            "AX3P@relay.example:51900".to_string(),
            "K7T2@127.0.0.1:51900".to_string(),
        ];
        save_recent_rooms(&path, &rooms).unwrap();
        assert_eq!(load_recent_rooms(&path), rooms);
        std::fs::write(&path, "AX3P@relay:51900\n\ninvalid\ncontrol\x07\n").unwrap();
        assert_eq!(load_recent_rooms(&path), ["AX3P@relay:51900", "invalid"]);
    }
}
