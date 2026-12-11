// Модуль диагностики и формирования баг-репортов.
// Подключается в `main.rs`: собирает сведения о системе, сети, процессах и профиле,
// маскирует имя пользователя Windows перед сохранением отчёта и отключает браузерные хоткеи WebView2.

/// Маскирует путь профиля и имя пользователя Windows, чтобы логи и отчёты можно было безопасно отправлять.
fn mask_text(text: &str) -> String {
    let mut result = text.to_string();
    if let Some(home) = std::env::var_os("USERPROFILE").and_then(|value| value.to_str().map(str::to_string)) {
        result = result.replace(&home, "%USERPROFILE%");
        if let Some(name) = std::path::Path::new(&home).file_name().and_then(|value| value.to_str()) {
            result = result.replace(name, "%USER%");
        }
    }
    result
}

#[cfg(windows)]
fn reg_value(path: &str, name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let path: Vec<u16> = format!("{path}\0").encode_utf16().collect();
    let name: Vec<u16> = format!("{name}\0").encode_utf16().collect();
    let mut size: u32 = 0;
    let probe = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, path.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
    };
    if probe != 0 || size == 0 {
        return None;
    }
    let mut buffer = vec![0u16; (size as usize / 2) + 1];
    let read = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, path.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buffer.as_mut_ptr() as *mut _, &mut size)
    };
    if read != 0 {
        return None;
    }
    let length = buffer.iter().position(|value| *value == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..length]))
}

#[cfg(not(windows))]
fn reg_value(_path: &str, _name: &str) -> Option<String> {
    None
}

fn windows_version_string() -> String {
    let key = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    let product = reg_value(key, "ProductName").unwrap_or_default();
    let display = reg_value(key, "DisplayVersion").unwrap_or_default();
    let build_text = reg_value(key, "CurrentBuildNumber")
        .or_else(|| reg_value(key, "CurrentBuild"))
        .unwrap_or_default();
    let build: u32 = build_text.parse().unwrap_or(0);
    let ubr = reg_value(key, "UBR").unwrap_or_default();
    // на Windows 11 в реестре до сих пор лежит ProductName = "Windows 10 ..."
    let name = if build >= 22000 {
        if product.is_empty() {
            "Windows 11".to_string()
        } else {
            product.replace("Windows 10", "Windows 11")
        }
    } else if product.is_empty() {
        "Windows 10".to_string()
    } else {
        product
    };
    let mut result = name;
    if !display.is_empty() {
        result.push(' ');
        result.push_str(&display);
    }
    if build > 0 {
        result.push_str(&format!(" (build {build}"));
        if !ubr.is_empty() {
            result.push('.');
            result.push_str(&ubr);
        }
        result.push(')');
    }
    result
}

fn webview2_version() -> String {
    reg_value("SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}", "pv")
        .or_else(|| reg_value("SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}", "pv"))
        .unwrap_or_else(|| "не найдена".to_string())
}

fn reachable(url: &str) -> String {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(8)))
        .user_agent("DropForge-Diagnostics/1.0")
        .build()
        .new_agent();
    match agent.head(url).call() {
        Ok(response) => format!("доступен (HTTP {})", response.status().as_u16()),
        Err(ureq::Error::StatusCode(code)) => format!("доступен (HTTP {code})"),
        Err(error) => format!("ошибка: {error}"),
    }
}

/// Отключает встроенные горячие клавиши WebView2 (Ctrl+F «найти», F3 и прочие
/// браузерные акселераторы): в приложении они не нужны и перекрывают свои.
#[cfg(windows)]
fn disable_browser_accelerators(window: &tauri::WebviewWindow) {
    let _ = window.with_webview(|webview| {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
        use windows_core::Interface;
        unsafe {
            let Ok(core) = webview.controller().CoreWebView2() else {
                return;
            };
            let Ok(settings) = core.Settings() else { return };
            let Ok(settings3) = settings.cast::<ICoreWebView2Settings3>() else {
                return;
            };
            let _ = settings3.SetAreBrowserAcceleratorKeysEnabled(false);
        }
    });
}

/// Tauri-команда: собирает полный диагностический отчёт, сохраняет его в `profile/diagnostics/` и возвращает в UI.
#[tauri::command]
fn diagnostics_report(app: tauri::AppHandle) -> Value {
    log_info("Диагностика: сбор отчёта");
    let profile = profile_dir();
    let dir = profile.join("diagnostics");
    let _ = std::fs::create_dir_all(&dir);
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("DropForge diagnostics"));
    lines.push(format!("version: {APP_VERSION}"));
    lines.push(format!("os: {} {}", std::env::consts::OS, std::env::consts::ARCH));
    lines.push(format!("windows: {}", windows_version_string()));
    lines.push(format!("webview2: {}", webview2_version()));
    lines.push(format!("exe: {}", mask_text(&std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_default())));
    lines.push(format!("data: {}", mask_text(&profile.display().to_string())));
    let exe_dir = std::env::current_exe().ok().and_then(|path| path.parent().map(|dir| dir.to_path_buf())).unwrap_or_default();
    // DropForge.exe и dropforge-tauri.exe — одно и то же приложение под разными
    // именами (релизная и dev-сборка), отсутствие второго — норма, а не поломка.
    for name in ["DropForge.exe", "dropforge-tauri.exe"] {
        let path = exe_dir.join(name);
        if let Ok(meta) = std::fs::metadata(&path) {
            lines.push(format!("file: {name} — {} байт, изменён {}", meta.len(), chrono::DateTime::<chrono::Utc>::from(meta.modified().unwrap_or(std::time::SystemTime::now())).to_rfc3339()));
        }
    }
    for name in ["watcher-svc\\dropforge-watcher-svc.exe", "pubsub-svc\\dropforge-pubsub-svc.exe"] {
        let path = exe_dir.join(name);
        if let Ok(meta) = std::fs::metadata(&path) {
            lines.push(format!("file: {name} — {} байт, изменён {}", meta.len(), chrono::DateTime::<chrono::Utc>::from(meta.modified().unwrap_or(std::time::SystemTime::now())).to_rfc3339()));
        } else {
            lines.push(format!("file: {name} — ОТСУТСТВУЕТ"));
        }
    }
    let settings = load_settings();
    let games: Vec<String> = settings.get("games").and_then(Value::as_array).map(|items| items.iter().map(|item| text_of(Some(item))).collect()).unwrap_or_default();
    lines.push(format!("settings.games: {}", games.join(", ")));
    lines.push(format!("settings.flags: autoClaim={} spade={} tray={}",
        settings.get("autoClaim").and_then(Value::as_bool).unwrap_or(false),
        settings.get("sendSpadeEvents").and_then(Value::as_bool).unwrap_or(false),
        settings.get("minimizeToTray").and_then(Value::as_bool).unwrap_or(false)));
    lines.push(format!("auth: {}", if load_token().is_some() { "токен есть" } else { "токена нет" }));
    let status = STATUS.lock().unwrap().clone();
    lines.push(format!("status: {status}"));
    let child = CHILD.lock().unwrap().as_ref().and_then(|child| child.id().into());
    lines.push(format!("watcher pid: {}", child.map(|pid| pid.to_string()).unwrap_or_else(|| "нет".into())));
    let pubsub_state = app.state::<MinerState>();
    let pubsub_status = {
        let mut guard = pubsub_state.pubsub.lock().unwrap();
        match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(None) => format!("works (pid {})", child.id()),
                Ok(Some(status)) => format!("exited (code {:?}), watchdog will restart", status.code()),
                Err(error) => format!("poll error: {error}"),
            },
            None => String::from("not running"),
        }
    };
    lines.push(format!("pubsub: {pubsub_status}"));
    let progress = read_json(progress_path()).unwrap_or(Value::Null);
    lines.push(format!("progress.at: {}", text_of(progress.get("at"))));
    lines.push(format!("progress.drops: {}", progress.get("drops").and_then(Value::as_object).map(|map| map.len()).unwrap_or(0)));
    let pending: Vec<&Value> = progress
        .get("drops")
        .and_then(Value::as_object)
        .map(|drops| {
            drops
                .values()
                .filter(|state| {
                    let claimed = state.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
                    let current = state.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    let required = state.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    !claimed && required > 0.0 && current >= required
                })
                .collect()
        })
        .unwrap_or_default();
    let pending_with_id = pending
        .iter()
        .filter(|state| state.get("instanceId").map(|value| !value.is_null()).unwrap_or(false))
        .count();
    lines.push(format!(
        "claims: ready to claim {} (with instance id: {})",
        pending.len(),
        pending_with_id
    ));
    // прогресс по дропам игр из очереди: минуты сейчас / сколько нужно
    if let Some(cache) = read_json(profile_dir().join("catalog-cache.json")) {
        let campaigns = cache.get("campaigns").and_then(Value::as_array).cloned().unwrap_or_default();
        let progress_drops = progress.get("drops").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut shown = 0usize;
        for campaign in &campaigns {
            let game_slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
            if !games.iter().any(|slug| slug == &game_slug) {
                continue;
            }
            let campaign_id = text_of(campaign.get("id"));
            let campaign_name = text_of(campaign.get("name"));
            for drop in campaign.get("timeBasedDrops").and_then(Value::as_array).cloned().unwrap_or_default() {
                let drop_id = text_of(drop.get("id"));
                let Some(state) = progress_drops.get(&drop_id) else { continue };
                if text_of(state.get("campaignId")) != campaign_id {
                    continue;
                }
                let claimed = state.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
                lines.push(format!(
                    "drop progress: {campaign_name} / {} — {}/{} мин{}",
                    text_of(drop.get("name")),
                    state.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0),
                    state.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0),
                    if claimed { " (получен)" } else { "" }
                ));
                shown += 1;
            }
        }
        if let Some(watch) = progress.get("watch") {
            let game = text_of(watch.get("game"));
            let minutes = watch.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0);
            if games.iter().any(|slug| slug == &game) {
                lines.push(format!("watch progress: {game} — {minutes:.0} мин (без кампании в каталоге)"));
                shown += 1;
            }
        }
        if shown == 0 {
            if games.iter().any(|slug| slug.starts_with("local:")) {
                lines.push(String::from("drop progress: локальная кампания — Twitch не отдаёт прогресс по таким дропсам"));
            } else {
                lines.push(String::from("drop progress: нет данных по играм из очереди"));
            }
        }
    }
    lines.push(format!("network gql.twitch.tv: {}", reachable("https://gql.twitch.tv")));
    lines.push(format!("network api.github.com: {}", reachable("https://api.github.com")));
    lines.push(format!("network drops.sunkwi.com: {}", reachable("https://drops.sunkwi.com/drops.json")));
    lines.push(String::from("logs:"));
    for entry in LOGS.lock().unwrap().iter().rev().take(300).rev() {
        lines.push(format!("  {entry}"));
    }
    let report = mask_text(&lines.join("\n"));
    let path = dir.join("latest.txt");
    let _ = std::fs::write(&path, &report);
    let _ = app.emit("log", json!({ "at": "", "level": "info", "message": "Отчёт диагностики сохранён" }));
    json!({ "path": mask_text(&path.display().to_string()), "text": report })
}

fn version_parts(value: &str) -> Vec<u32> {
    value.trim_start_matches('v').split('.').map(|part| part.parse::<u32>().unwrap_or(0)).collect()
}

fn version_greater(latest: &str, current: &str) -> bool {
    let left = version_parts(latest);
    let right = version_parts(current);
    for index in 0..left.len().max(right.len()) {
        let a = *left.get(index).unwrap_or(&0);
        let b = *right.get(index).unwrap_or(&0);
        if a != b {
            return a > b;
        }
    }
    false
}

fn clipboard_copy(text: &str) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
        use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return false;
            }
            EmptyClipboard();
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if handle.is_null() {
                CloseClipboard();
                return false;
            }
            let pointer = GlobalLock(handle) as *mut u16;
            if pointer.is_null() {
                CloseClipboard();
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), pointer, wide.len());
            GlobalUnlock(handle);
            if SetClipboardData(CF_UNICODETEXT as u32, handle as HANDLE).is_null() {
                CloseClipboard();
                return false;
            }
            CloseClipboard();
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

fn last_error_line() -> String {
    let logs = LOGS.lock().unwrap();
    for entry in logs.iter().rev() {
        if entry.get("level").and_then(Value::as_str) == Some("error") {
            return mask_text(&text_of(entry.get("message")));
        }
    }
    String::from("нет")
}

/// Требуемый бейдж для эволюции (Pokémon First Partners / Evolutions).
fn evolution_prereq(name: &str) -> Option<&'static str> {
    match name {
        "Ivysaur" => Some("Bulbasaur"),
        "Venusaur" => Some("Ivysaur"),
        "Charmeleon" => Some("Charmander"),
        "Charizard" => Some("Charmeleon"),
        "Wartortle" => Some("Squirtle"),
        "Blastoise" => Some("Wartortle"),
        "Haunter" => Some("Gastly"),
        "Gengar" => Some("Haunter"),
        "Raichu" => Some("Pikachu"),
        "Prinplup" => Some("Piplup"),
        "Empoleon" => Some("Prinplup"),
        "Golduck" => Some("Psyduck"),
        "Slowbro" => Some("Slowpoke"),
        "Snorlax" => Some("Munchlax"),
        _ => None,
    }
}

fn short_summary() -> String {
    let settings = load_settings();
    let games: Vec<String> = settings.get("games").and_then(Value::as_array).map(|items| items.iter().map(|item| text_of(Some(item))).collect()).unwrap_or_default();
    let running = STATUS.lock().unwrap().get("running").and_then(Value::as_bool).unwrap_or(false);
    let windows = format!(
        "{} {} (build {})",
        reg_value("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion", "ProductName").unwrap_or_default(),
        reg_value("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion", "DisplayVersion").unwrap_or_default(),
        reg_value("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion", "CurrentBuild").unwrap_or_default()
    );
    format!(
        "DropForge {APP_VERSION} · {windows}\nочередь: {} · фарм: {} · вход: {}\nwebview2: {}\nпоследняя ошибка: {}",
        if games.is_empty() { "пусто".to_string() } else { games.join(", ") },
        if running { "идёт" } else { "не запущен" },
        if load_token().is_some() { "да" } else { "нет" },
        webview2_version(),
        last_error_line()
    )
}

#[tauri::command]
fn report_summary() -> Value {
    let text = short_summary();
    let copied = clipboard_copy(&text);
    json!({ "text": text, "copied": copied })
}

#[tauri::command]
fn report_issue(app: tauri::AppHandle, comment: String) -> Value {
    let diagnostics = diagnostics_report(app.clone());
    let body = diagnostics.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    let summary = short_summary();
    let content = format!(
        "{summary}\n\n--- комментарий пользователя ---\n{}\n\n--- диагностика ---\n{body}\n",
        comment.trim()
    );
    let name = format!("DropForge-report-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let downloads = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|home| home.join("Downloads"))
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(profile_dir);
    let path = downloads.join(&name);
    if let Err(error) = std::fs::write(&path, &content) {
        return json!({ "ok": false, "error": error.to_string() });
    }
    register_export(&path);
    let copied = clipboard_copy(&summary);
    let mut explore = Command::new("explorer");
    explore.arg(format!("/select,\"{}\"", path.display()));
    hide_console(&mut explore);
    let _ = explore.spawn();
    json!({ "ok": true, "path": mask_text(&path.display().to_string()), "summary": summary, "copied": copied })
}

#[tauri::command]
fn logs_open() -> Value {
    let path = log_file_path();
    if !path.exists() {
        return json!({ "ok": false, "error": "журнал ещё пуст" });
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = format!("{}\0", path.display()).encode_utf16().collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    json!({ "ok": true })
}

#[tauri::command]
fn diagnostics_open() -> Value {
    let path = profile_dir().join("diagnostics").join("latest.txt");
    if !path.exists() {
        return json!({ "ok": false, "error": "отчёт ещё не собран" });
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = format!("{}\0", path.display()).encode_utf16().collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    if let Ok(content) = std::fs::read_to_string(&path) {
        let _ = clipboard_copy(&content);
    }
    json!({ "ok": true, "path": mask_text(&path.display().to_string()) })
}

