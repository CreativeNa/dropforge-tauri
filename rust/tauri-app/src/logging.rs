// Модуль логирования и управления единственным экземпляром процесса.
// Подключается в `main.rs` через `include!`: пишет события в `app.log` с ротацией,
// хранит кольцевой буфер последних записей для UI и блокирует повторный запуск приложения.

/// Максимальный размер `app.log` (~1.2 МБ) перед ротацией в `app.1.log`.
const LOG_MAX_BYTES: u64 = 1_200_000;
const LOG_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;
static LOG_FILE_LOCK: Mutex<()> = Mutex::new(());

fn log_file_path() -> PathBuf {
    profile_dir().join("logs").join("app.log")
}

/// Удаляет устаревшие ротированные логи и старые файлы диагностики (> 7 дней),
/// чтобы папка профиля не разрасталась на диске.
fn cleanup_old_logs() {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(LOG_RETENTION_SECS));
    let Some(cutoff) = cutoff else { return };

    for (subdir, keep_name) in [("logs", "app.log"), ("diagnostics", "latest.txt")] {
        let dir = profile_dir().join(subdir);
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == keep_name {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if modified < cutoff {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

fn write_log_line(level: &str, message: &str) {
    let _guard = LOG_FILE_LOCK.lock();
    let dir = profile_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("app.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > LOG_MAX_BYTES {
            let _ = std::fs::remove_file(dir.join("app.1.log"));
            let _ = std::fs::rename(&path, dir.join("app.1.log"));
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let _ = writeln!(file, "{stamp} [{level}] {}", message.replace('\n', " / "));
    }
}

/// Пишет строку в `app.log` (с ротацией) и кладёт запись в буфер `LOGS` для UI (не более 500 записей).
fn push_log(level: &str, message: String) {
    write_log_line(level, &message);
    let entry = json!({ "at": chrono::Utc::now().to_rfc3339(), "level": level, "message": message });
    let mut logs = LOGS.lock().unwrap();
    logs.push(entry);
    if logs.len() > 500 {
        let extra = logs.len() - 500;
        logs.drain(0..extra);
    }
}

fn log_info(message: impl Into<String>) {
    push_log("info", message.into());
}

fn log_warn(message: impl Into<String>) {
    push_log("warn", message.into());
}

fn log_error(message: impl Into<String>) {
    push_log("error", message.into());
}

/// Не даём запустить вторую копию: именованный мьютекс на процесс.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

/// Второй запуск: показываем уже работающее окно.
fn focus_existing_window() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        let title: Vec<u16> = "DropForge\0".encode_utf16().collect();
        let handle = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
        if !handle.is_null() {
            unsafe {
                ShowWindow(handle, SW_RESTORE);
                SetForegroundWindow(handle);
            }
        }
    }
}

/// Проверяет через именованный мьютекс Windows, запущена ли уже другая копия DropForge.
/// Возвращает `true`, если экземпляр уже существует.
fn single_instance() -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let mut name: Vec<u16> = "Local\\DropForgeTauriSingleInstance".encode_utf16().collect();
    name.push(0);
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if handle.is_null() {
            return true;
        }
        GetLastError() == ERROR_ALREADY_EXISTS
    }
}

