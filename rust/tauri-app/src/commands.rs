// Модуль Tauri-команд (`#[tauri::command]`), доступных фронтенду через `tauri-shim.js`.
// Подключается в `main.rs`: обрабатывает действия пользователя (настройки, очередь игр,
// старт/стоп фарма, клейм дропов, обновление каталога, работу со стриками и буфером обмена).

/// Tauri-команда: применяет частичный патч к `settings.json`; при смене `refreshMinutes` обновляет каталог в фоне.
#[tauri::command]
fn settings_save(app: tauri::AppHandle, patch: Value) -> Value {
    log_info(format!("Настройки: {}", patch.to_string().chars().take(300).collect::<String>()));
    let mut settings = load_settings();
    let refresh_changed = patch.get("refreshMinutes").is_some();
    if let (Some(target), Some(source)) = (settings.as_object_mut(), patch.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    match save_settings(&settings) {
        Ok(()) => {
            if refresh_changed {
                let handle = app.clone();
                std::thread::spawn(move || {
                    let _ = refresh_catalog();
                    let _ = handle.emit("state", snapshot_from_profile());
                });
            }
            snapshot_from_profile()
        }
        Err(error) => json!({ "error": error }),
    }
}

/// Tauri-команда: добавляет или убирает игру (`slug`) из очереди фарма в `settings.json`.
#[tauri::command]
fn games_toggle(slug: String) -> Value {
    log_info(format!("Игры: переключение {slug}"));
    let mut settings = load_settings();
    let mut games = settings_games();
    if let Some(position) = games.iter().position(|item| item == &slug) {
        games.remove(position);
    } else {
        games.push(slug);
    }
    settings["games"] = json!(games);
    let _ = save_settings(&settings);
    snapshot_from_profile()
}

#[tauri::command]
fn games_pin(slug: String) -> Value {
    log_info(format!("Игры: закрепление {slug}"));
    let mut settings = load_settings();
    let mut pinned: Vec<String> = settings
        .get("pinned")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|value| text_of(Some(value))).collect())
        .unwrap_or_default();
    if let Some(position) = pinned.iter().position(|item| item == &slug) {
        pinned.remove(position);
    } else {
        pinned.push(slug);
    }
    settings["pinned"] = json!(pinned);
    let _ = save_settings(&settings);
    snapshot_from_profile()
}

#[tauri::command]
fn games_select_only(slugs: Vec<String>) -> Value {
    let mut settings = load_settings();
    settings["games"] = json!(slugs);
    let _ = save_settings(&settings);
    snapshot_from_profile()
}

#[tauri::command]
fn farm_game(app: tauri::AppHandle, slug: String) -> Value {
    log_info(format!("Фарм: выбран канал/игра {slug}"));
    let mut settings = load_settings();
    let games = settings_games();
    if !games.iter().any(|item| item == &slug) {
        settings["games"] = json!([slug]);
        let _ = save_settings(&settings);
    }
    *STOPPING.lock().unwrap() = false;
    *GAMES.lock().unwrap() = vec![slug.clone()];
    *GAME_INDEX.lock().unwrap() = 0;
    let handle = app.clone();
    std::thread::spawn(move || {
        let _ = start_miner(Some(handle.clone()), &slug);
        let _ = handle.emit("state", snapshot_from_profile());
    });
    snapshot_from_profile()
}

#[tauri::command]
fn farm_clear() -> Value {
    log_info("Фарм: очередь очищена");
    let mut settings = load_settings();
    settings["games"] = json!([]);
    let _ = save_settings(&settings);
    *GAMES.lock().unwrap() = Vec::new();
    *GAME_INDEX.lock().unwrap() = 0;
    let _ = stop_miner();
    snapshot_from_profile()
}

#[tauri::command]
fn farm_skip(app: tauri::AppHandle) -> Value {
    log_info("Фарм: пропуск текущей игры");
    let handle = app.clone();
    std::thread::spawn(move || {
        advance_game(Some(handle.clone()));
        let _ = handle.emit("state", snapshot_from_profile());
    });
    snapshot_from_profile()
}

#[tauri::command]
fn auth_login_browser() -> Result<Value, String> {
    Err("В Tauri-сборке используйте вход по коду устройства".into())
}

#[tauri::command]
fn app_init() -> Value {
    snapshot_from_profile()
}

/// Проверить канал: существует ли он и есть ли у него сейчас локальные дропсы.
#[tauri::command]
fn local_check_channel(login: String) -> Value {
    let login = login.trim().trim_start_matches('@').to_lowercase();
    if login.is_empty() {
        return json!({ "error": "Укажите логин канала" });
    }
    if channel_id_by_login(&login).is_none() {
        return json!({ "error": format!("Канал {login} не найден") });
    }
    let mut settings = load_settings();
    settings["localChannel"] = json!(login);
    let _ = save_settings(&settings);
    let token = load_token().unwrap_or_default();
    let found = if token.is_empty() {
        0
    } else {
        refresh_local_into_cache(&token)
    };
    settings = load_settings();
    settings["localCheck"] = json!({
        "login": login,
        "at": chrono::Utc::now().to_rfc3339(),
        "found": found,
    });
    let _ = save_settings(&settings);
    snapshot_from_profile()
}

#[tauri::command]
fn local_clear_channel() -> Value {
    let mut settings = load_settings();
    settings["localChannel"] = json!("");
    settings["localCheck"] = Value::Null;
    let _ = save_settings(&settings);
    if let Some(token) = load_token() {
        refresh_local_into_cache(&token);
    }
    snapshot_from_profile()
}

const HASH_DETAILS: &str = "039277bf98f3130929262cc7c6efd9c141ca3749cb6dca442fc8ead9a53f77c1";
const HASH_CLAIM: &str = "a455deea71bdc9015b78eb49f4acfbce8baa7ccbedd28e549bb025bd0f751930";

/// Забирает все готовые награды: идёт по кампаниям из инвентаря и их деталям.
/// Собирает все готовые к получению дропы через Twitch GQL `DropsPage_ClaimDropRewards` и обновляет `progress.json`.
fn claim_all() -> Value {
    let Some(token) = load_token() else {
        return json!({ "error": "нужен вход в Twitch" });
    };

    let mut claimed = 0usize;
    let mut failed = 0usize;
    let mut seen = 0usize;

    for campaign in inventory_campaigns(&token) {
        for drop in campaign
            .get("timeBasedDrops")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let self_state = drop.get("self").cloned().unwrap_or(Value::Null);
            let instance = text_of(self_state.get("dropInstanceID"));
            if instance.is_empty() {
                continue;
            }
            if self_state.get("isClaimed").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let required = drop.get("requiredMinutesWatched").and_then(Value::as_f64).unwrap_or(0.0);
            let watched = self_state.get("currentMinutesWatched").and_then(Value::as_f64).unwrap_or(0.0);
            if watched < required || required <= 0.0 {
                continue;
            }
            seen += 1;
            let response = gql_value(
                &token,
                "DropsPage_ClaimDropRewards",
                HASH_CLAIM,
                json!({ "input": { "dropInstanceID": instance } }),
            );
            let status = response
                .and_then(|data| data.get("claimDropRewards").cloned())
                .and_then(|value| value.get("status").cloned())
                .map(|value| text_of(Some(&value)))
                .unwrap_or_default();
            if status == "ELIGIBLE_FOR_ALL" || status == "DROP_INSTANCE_ALREADY_CLAIMED" {
                claimed += 1;
            } else {
                failed += 1;
            }
        }
    }

    json!({ "ok": true, "claimable": seen, "claimed": claimed, "failed": failed })
}
#[tauri::command]
fn drops_progress() -> Value {
    match refresh_progress() {
        Ok(payload) => {
            let drops = payload.get("drops").and_then(Value::as_object).map(|map| map.len()).unwrap_or(0);
            push_log("info", format!("Прогресс обновлён: {drops} дропов"));
        }
        Err(error) => push_log("warn", format!("Прогресс недоступен: {error}")),
    }
    snapshot_from_profile()
}

#[tauri::command]
fn drops_claim_all(app: tauri::AppHandle) -> Value {
    let result = claim_all();
    push_log("info", format!("Клейм: {result}"));
    let snapshot = snapshot_from_profile();
    let _ = app.emit("state", snapshot.clone());
    snapshot
}


/// Tauri-команда: запускает фарм текущей очереди игр (или первой доступной) в фоновом потоке.
#[tauri::command]
fn farm_start(app: tauri::AppHandle) -> Value {
    let settings = read_json(profile_dir().join("settings.json")).unwrap_or(Value::Null);
    let games: Vec<String> = settings
        .get("games")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|value| text_of(Some(value))).collect())
        .unwrap_or_default();
    let slug = games.first().cloned().unwrap_or_default();
    if slug.is_empty() {
        push_log("warn", "Очередь пуста: добавьте игру кнопкой «+» на карточке".to_string());
        *STATUS.lock().unwrap() = json!({
            "state": "idle",
            "running": false,
            "message": "Очередь пуста: добавьте игру кнопкой «+»",
            "channel": Value::Null,
            "game": Value::Null,
        });
        let snapshot = snapshot_from_profile();
        let _ = app.emit("state", snapshot.clone());
        return snapshot;
    }
    *STOPPING.lock().unwrap() = false;
    *GAMES.lock().unwrap() = games;
    *GAME_INDEX.lock().unwrap() = 0;
    log_info(format!("Фарм: запуск игры {slug}"));
    let result = start_miner(Some(app.clone()), &slug);
    if let Some(error) = result.get("error") {
        push_log("warn", format!("Автофарм не запущен: {error}"));
    } else if !STREAK_ACTIVE.lock().unwrap().is_null() {
        push_log("info", "Стрик остановлен: запущен фарм дропов".to_string());
        stop_streak();
    }
    let snapshot = snapshot_from_profile();
    let _ = app.emit("state", snapshot.clone());
    snapshot
}

/// Tauri-команда: останавливает активный фарм и очищает состояние автовозобновления.
#[tauri::command]
fn farm_stop(app: tauri::AppHandle) -> Value {
    let _ = stop_miner();
    let snapshot = snapshot_from_profile();
    let _ = app.emit("state", snapshot.clone());
    snapshot
}

#[tauri::command]
async fn auth_login_device(app: tauri::AppHandle) -> Result<Value, String> {
    log_info("Вход: запуск device flow");
    let started = device_start()?;
    *DEVICE.lock().unwrap() = json!({ "userCode": started.get("userCode"), "uri": started.get("uri") });
    open_external(text_of(started.get("uri")));
    let _ = app.emit("device-code", started.clone());
    let _ = app.emit("state", snapshot_from_profile());
    let token = tauri::async_runtime::spawn_blocking(move || device_poll(started))
        .await
        .map_err(|error| format!("поток входа: {error}"))??;
    *DEVICE.lock().unwrap() = Value::Null;
    // Полученный токен нужно сохранить, иначе вход «успешен», а профиль пуст.
    match save_token(token.trim()) {
        Some(_) => {
            log_info("Вход: токен устройства сохранён");
            Ok(snapshot_from_profile())
        }
        None => {
            log_error("Вход: Twitch не принял токен устройства");
            Err("Twitch не принял токен устройства".into())
        }
    }
}

#[tauri::command]
fn auth_login_token(token: String) -> Result<Value, String> {
    log_info("Вход: токен вставлен вручную");
    match save_token(token.trim()) {
        Some(_) => {
            log_info("Вход: токен принят");
            Ok(snapshot_from_profile())
        }
        None => {
            log_error("Вход: токен не принят Twitch");
            Err("Токен не принят Twitch".into())
        }
    }
}

fn exports_path() -> PathBuf {
    profile_dir().join("exports.json")
}

fn register_export(path: &std::path::Path) {
    let mut list = read_json(exports_path())
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    list.push(json!(path.display().to_string()));
    let _ = std::fs::write(exports_path(), serde_json::to_string(&Value::Array(list)).unwrap_or_default());
}

/// Удаляем отчёты, которые приложение сохраняло в «Загрузки».
fn cleanup_exports() {
    if let Some(items) = read_json(exports_path()).and_then(|value| value.as_array().cloned()) {
        for item in items {
            let path = std::path::PathBuf::from(text_of(Some(&item)));
            if path.is_file() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    // отчёты старых версий, созданные без реестра
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let downloads = std::path::PathBuf::from(home).join("Downloads");
        if let Ok(entries) = std::fs::read_dir(&downloads) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("DropForge-report-") && name.ends_with(".txt") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// Полный сброс профиля: как после чистой установки.
fn reset_profile() {
    cleanup_exports();
    let profile = profile_dir();
    for name in [
        "tauri-auth.json",
        "auth.json",
        "progress.json",
        "catalog-cache.json",
        "settings.json",
        "farm-state.json",
        "snapshot.json",
        "exports.json",
    ] {
        let _ = std::fs::remove_file(profile.join(name));
    }
    let diagnostics = profile.join("diagnostics");
    if diagnostics.is_dir() {
        let _ = std::fs::remove_dir_all(&diagnostics);
    }
    let _ = std::fs::create_dir_all(&profile);
}

/// Tauri-команда: выходит из аккаунта, останавливает все sidecar-процессы и очищает локальные данные профиля.
#[tauri::command]
fn auth_logout(app: tauri::AppHandle) -> Value {
    log_info("Аккаунт: выход, сброс профиля");
    // останавливаем всё, что связано с фармом
    stop_miner();
    if let Some(state) = app.try_state::<MinerState>() {
        if let Some(mut child) = state.pubsub.lock().unwrap().take() {
            let _ = child.kill();
        }
    }
    *GAMES.lock().unwrap() = Vec::new();
    *GAME_INDEX.lock().unwrap() = 0;
    *STOPPING.lock().unwrap() = false;
    *STATUS.lock().unwrap() = json!({ "state": "idle", "running": false, "message": "Готов к работе", "channel": null, "game": null });
    LOGS.lock().unwrap().clear();
    set_auth_state(Value::Null);
    // удаляем данные пользователя: токен, прогресс, кэш, настройки
    reset_profile();
    push_log("info", "Выход: данные профиля очищены".to_string());
    let _ = app.emit("state", snapshot_from_profile());
    snapshot_from_profile()
}

/// Tauri-команда: принудительно обновляет каталог и прогресс дропов в фоне с отправкой события `refresh`.
#[tauri::command]
fn inventory_refresh(app: tauri::AppHandle) -> Value {
    log_info("Склад: обновление запущено");
    let handle = app.clone();
    std::thread::spawn(move || {
        let _ = handle.emit("refresh", json!({ "active": true }));
        if let Err(error) = refresh_catalog() {
            eprintln!("refresh error: {error}");
        }
        let snapshot = snapshot_from_profile();
        let _ = handle.emit("refresh", json!({ "active": false }));
        let _ = handle.emit("state", snapshot);
    });
    snapshot_from_profile()
}

/// Принудительное обновление списка бейджей: перечитываем каталог кампаний и
/// инвентарь Twitch (полученные награды, значки), затем отдаём свежий снапшот.
#[tauri::command]
fn badges_refresh(app: tauri::AppHandle) -> Value {
    log_info("Бейджи: обновление запущено");
    let handle = app.clone();
    std::thread::spawn(move || {
        let _ = handle.emit("refresh", json!({ "active": true }));
        if let Err(error) = refresh_catalog() {
            eprintln!("refresh error: {error}");
        }
        match refresh_progress() {
            Ok(_) => log_info("Бейджи: инвентарь обновлён"),
            Err(error) => log_info(format!("Бейджи: инвентарь недоступен ({error})")),
        }
        let snapshot = snapshot_from_profile();
        let _ = handle.emit("refresh", json!({ "active": false }));
        let _ = handle.emit("state", snapshot);
    });
    snapshot_from_profile()
}

static LAST_PROGRESS_REFRESH: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
fn progress_refresh_due() -> bool {
    let mut last = LAST_PROGRESS_REFRESH.lock().unwrap();
    let due = last.map(|at| at.elapsed() >= std::time::Duration::from_secs(300)).unwrap_or(true);
    if due {
        *last = Some(std::time::Instant::now());
    }
    due
}

#[tauri::command]
fn app_snapshot_stamp() -> Value {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for name in ["catalog-cache.json", "progress.json", "settings.json", "auth.json", "streaks.json"] {
        if let Ok(meta) = std::fs::metadata(profile_dir().join(name)) {
            meta.len().hash(&mut hasher);
            if let Ok(modified) = meta.modified() {
                if let Ok(span) = modified.duration_since(std::time::UNIX_EPOCH) {
                    span.as_nanos().hash(&mut hasher);
                }
            }
        }
    }
    STATUS.lock().unwrap().to_string().hash(&mut hasher);
    STREAK_ACTIVE.lock().unwrap().to_string().hash(&mut hasher);
    STREAK_CHILD.lock().unwrap().as_ref().map(|child| child.id()).hash(&mut hasher);
    CHILD.lock().unwrap().as_ref().map(|child| child.id()).hash(&mut hasher);
    json!({ "stamp": format!("{:x}", hasher.finish()) })
}

/// Отпечаток каталога: пока он не меняется, не гоняем 250 КБ кампаний в UI.
fn catalog_stamp() -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Ok(meta) = std::fs::metadata(profile_dir().join("catalog-cache.json")) {
        meta.len().hash(&mut hasher);
        if let Ok(modified) = meta.modified() {
            if let Ok(span) = modified.duration_since(std::time::UNIX_EPOCH) {
                span.as_nanos().hash(&mut hasher);
            }
        }
    }
    format!("{:x}", hasher.finish())
}

/// Возвращает полный снимок состояния либо лёгкую дельту без `campaigns`, если `since` совпадает с текущим `catalog_stamp()`.
fn snapshot_for_ui(since: Option<String>) -> Value {
    let mut snapshot = snapshot_from_profile();
    let stamp = catalog_stamp();
    let same_catalog = since.as_deref() == Some(stamp.as_str());
    if let Some(object) = snapshot.as_object_mut() {
        object.insert("catalogStamp".into(), json!(stamp));
        if same_catalog {
            if let Some(progress) = read_json(progress_path()) {
                if let Some(drops) = progress.get("drops") {
                    object.insert("progressDrops".into(), drops.clone());
                }
            }
            object.insert("campaigns".into(), json!([]));
        }
    }
    snapshot
}

#[tauri::command]
fn app_snapshot(since: Option<String>) -> Value {
    snapshot_for_ui(since)
}

fn exe_fingerprint() -> (String, String) {
    static CACHE: OnceLock<(String, String)> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let path = std::env::current_exe().unwrap_or_default();
            let hash = std::fs::read(&path)
                .ok()
                .map(|bytes| sha256_hex(&bytes))
                .map(|hash| hash.chars().take(12).collect::<String>())
                .unwrap_or_default();
            let built = std::fs::metadata(&path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .map(|time| chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339())
                .unwrap_or_default();
            (hash, built)
        })
        .clone()
}

#[tauri::command]
fn app_language() -> Value {
    json!({
        "language": effective_language(&load_settings()),
        "system": system_language(),
    })
}

#[tauri::command]
fn app_version() -> Value {
    let (build, built_at) = exe_fingerprint();
    json!({ "app": env!("CARGO_PKG_VERSION"), "electron": null, "build": build, "builtAt": built_at })
}

#[tauri::command]
fn app_data_dir() -> Value {
    json!(profile_dir().to_string_lossy().to_string())
}

/// Установленная копия (её кладёт NSIS).
fn install_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let dir = std::path::PathBuf::from(base).join("DropForge");
    if dir.is_dir() { Some(dir) } else { None }
}

/// Текущая копия не совпадает с установленной — значит запущена старая.
fn legacy_state() -> Value {
    let current = std::env::current_exe().ok();
    let install = install_dir().and_then(|dir| {
        let exe = dir.join("dropforge-tauri.exe");
        if exe.is_file() { Some(exe) } else { None }
    });
    let current_text = current.as_ref().map(|path| path.display().to_string()).unwrap_or_default();
    let install_text = install.as_ref().map(|path| path.display().to_string()).unwrap_or_default();
    let stale = !install_text.is_empty() && current_text != install_text;
    json!({
        "currentExe": current_text,
        "installExe": install_text,
        "stale": stale,
    })
}

/// Запустить установленную копию и закрыть текущую.
#[tauri::command]
fn legacy_launch() -> Value {
    let Some(install) = install_dir().map(|dir| dir.join("dropforge-tauri.exe")) else {
        return json!({ "error": "установленная копия не найдена" });
    };
    if !install.is_file() {
        return json!({ "error": "установленная копия не найдена" });
    }
    let exe: Vec<u16> = format!("{}\0", install.display()).encode_utf16().collect();
    let dir = install.parent().map(|path| path.display().to_string()).unwrap_or_default();
    let workdir: Vec<u16> = format!("{dir}\0").encode_utf16().collect();
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        unsafe {
            ShellExecuteW(std::ptr::null_mut(), operation.as_ptr(), exe.as_ptr(), std::ptr::null(), workdir.as_ptr(), SW_SHOWNORMAL);
        }
        std::process::exit(0);
    }
    #[cfg(not(windows))]
    {
        json!({ "error": "только для Windows" })
    }
}

/// Убрать старые файлы рядом с запущенной копией и вторую установку в Programs.
/// Проверяет, является ли путь точкой повторной обработки Windows (symlink/junction), чтобы не удалять чужие папки.
#[cfg(windows)]
fn is_reparse_point(path: &std::path::Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.file_attributes() & 0x400 != 0,
        Err(_) => true,
    }
}

#[cfg(not(windows))]
fn is_reparse_point(_path: &std::path::Path) -> bool {
    false
}

fn legacy_cleanup() {
    let current = std::env::current_exe().ok();
    let install = install_dir();
    if let (Some(current), Some(install)) = (current.as_ref(), install.as_ref()) {
        let running_installed = current.starts_with(install);
        if running_installed {
            if let Some(base) = std::env::var_os("LOCALAPPDATA") {
                let duplicate = std::path::PathBuf::from(base).join("Programs").join("DropForge");
                if duplicate.is_dir() && !duplicate.starts_with(install) && !is_reparse_point(&duplicate) {
                    let _ = std::fs::remove_dir_all(&duplicate);
                }
            }
        }
        if running_installed {
            let leftovers = install.join("_up_");
            if leftovers.is_dir() && !is_reparse_point(&leftovers) {
                let _ = std::fs::remove_dir_all(&leftovers);
            }
        }
        if let Some(dir) = current.parent() {
            let legacy = dir.join("DropForge.exe");
            if legacy.is_file() && legacy != *current {
                let _ = std::fs::remove_file(&legacy);
            }
        }
    }
}

/// Кнопки, которым нужен движок: честно сообщаем, что ещё не подключено.
/// Открывает ссылку в браузере без командной оболочки (никаких cmd/start).
/// Безопасно открывает только `http://` и `https://` URL во внешнем браузере (защита от запуска произвольных протоколов).
fn open_url(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    // управляющие символы и пробелы в URL не допускаем
    if url.chars().any(|ch| ch.is_control() || ch == ' ' || ch == '"') {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = format!("{url}\0").encode_utf16().collect();
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        (result as isize) > 32
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn open_external(url: String) {
    let _ = open_url(&url);
}
#[tauri::command]
fn shell_open(url: String) -> Value {
    let ok = open_url(&url);
    json!({ "ok": ok })
}

#[tauri::command]
fn clipboard_copy_text(text: String) -> Value {
    json!({ "ok": clipboard_copy(&text) })
}

#[tauri::command]
fn app_quit(app: tauri::AppHandle) {
    log_info("Приложение: выход по команде");
    app.exit(0);
}
#[tauri::command]
fn not_wired() -> Value {
    json!({ "error": "ещё не подключено в Tauri-сборке" })
}

