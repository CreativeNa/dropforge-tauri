#![cfg_attr(windows, windows_subsystem = "windows")]

//! Шелл на Tauri: окно с текущим UI DropForge и данными из портативного профиля.
//!
//! Команды повторяют контракт preload-моста Electron. Пока сеть и фарм живут
//! в отдельных сервисах, Tauri читает профиль (`data/profile`) и отдаёт снимок;
//! кнопки, которым нужен движок, честно отвечают «пока не подключено».

use serde_json::{json, Map, Value};
use std::path::PathBuf;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager, WindowEvent};

/// Пути и токены из окружения — только для отладочной сборки.
/// В релизе переменные игнорируются: иначе их можно использовать для подмены исполняемых файлов.
fn debug_env(name: &str) -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(name).ok()
    } else {
        None
    }
}

fn portable_root() -> PathBuf {
    // DROPFORGE_DATA позволяет dev-сборке работать с профилем установленного приложения
    if let Some(dir) = debug_env("DROPFORGE_DATA") {
        let candidate = PathBuf::from(dir);
        if std::fs::create_dir_all(candidate.join("profile")).is_ok() {
            return candidate;
        }
    }
    // рядом с exe: <dir>/data/profile; иначе — %APPDATA%/DropForge/data/profile
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("data");
            if candidate.is_dir() {
                return candidate;
            }
            if std::fs::create_dir_all(candidate.join("profile")).is_ok() {
                return candidate;
            }
        }
    }
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("DropForge").join("data")
}

fn profile_dir() -> PathBuf {
    portable_root().join("profile")
}

fn read_json(path: PathBuf) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    // файлы могли быть записаны с BOM — срезаем его перед разбором
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str(text).ok()
}

/// Запись через временный файл и rename: обрыв посреди записи (крах, выключение, чтение
/// в этот момент другим потоком) не оставит обрезанный JSON, который `load_*` принял бы за
/// пустое состояние и затёр бы настоящее. Если rename не удался — пишем напрямую, как раньше.
fn write_atomic(path: impl AsRef<std::path::Path>, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = path.as_ref();
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.file_name().map(|value| value.to_os_string()).unwrap_or_default();
    name.push(format!(".{}.{}.tmp", std::process::id(), n));
    let tmp = path.with_file_name(name);
    let staged = std::fs::write(&tmp, contents.as_ref()).and_then(|_| std::fs::rename(&tmp, path));
    if staged.is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(path, contents.as_ref())
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn campaign_view(raw: &Value) -> Value {
    let game = raw.get("game").cloned().unwrap_or(Value::Null);
    // локальные кампании приходят уже в виде готовых дропов
    let ready_drops = raw.get("drops").and_then(Value::as_array).cloned();
    let drops: Vec<Value> = if let Some(existing) = ready_drops {
        existing
    } else {
        raw
        .get("timeBasedDrops")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|drop| {
            let required = drop
                .get("requiredMinutesWatched")
                .and_then(Value::as_f64)
                .or_else(|| drop.get("requiredMinutes").and_then(Value::as_f64))
                .unwrap_or(0.0);
            if let Some(existing) = drop.get("benefits").and_then(Value::as_array) {
                return json!({
                    "id": drop.get("id"),
                    "name": drop.get("name"),
                    "startsAt": drop.get("startsAt").or_else(|| drop.get("startAt")),
                    "endsAt": drop.get("endsAt").or_else(|| drop.get("endAt")),
                    "requiredMinutes": required,
                    "requiredSubs": drop.get("requiredSubs").cloned().unwrap_or(json!(0)),
                    "currentMinutes": 0,
                    "remainingMinutes": required,
                    "progress": 0,
                    "isClaimed": false,
                    "canClaim": false,
                    "note": drop.get("note").cloned().unwrap_or(json!("")),
                    "benefits": existing,
                });
            }
            let benefits: Vec<Value> = drop
                .get("benefitEdges")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|edge| edge.get("benefit"))
                .map(|benefit| {
                    let mut name = text_of(benefit.get("name"));
                    let mut image = benefit.get("imageAssetURL").cloned().unwrap_or(Value::Null);
                    let mut badge = benefit.get("badge").and_then(Value::as_bool).unwrap_or(false);
                    // у GTAVI локальная версия тоже отдаёт «сундуки»: подменяем на реальные награды
                    if text_of(raw.get("name")).to_lowercase().contains("gtavi") {
                        let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                        let is_badge_chest = name.to_lowercase().contains("badge") || badge;
                        let replacement: Option<(&str, &str, bool)> = match (subs, is_badge_chest) {
                            (1, true) => Some(("Welcome 2 Miami", "https://static-cdn.jtvnw.net/badges/v1/1c51d343-754e-4fee-a717-ec95cafb5482/3", true)),
                            (2, true) => Some(("Scored Big", "https://static-cdn.jtvnw.net/badges/v1/2acfc5b8-7907-4b05-9b30-e211a93ffc63/3", true)),
                            (3, true) => Some(("Bleed Miami", "https://static-cdn.jtvnw.net/badges/v1/c7b8fc7d-7ebd-46e1-8f57-cc58ce51a9d1/3", true)),
                            (1, false) => Some(("BustedPlz", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_fba1756b9e5f443c9725542b78f93b11/default/dark/3.0", false)),
                            (2, false) => Some(("DinoBusted", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_a021fa5191714969829fee79badc0756/default/dark/3.0", false)),
                            (3, false) => Some(("SabaBusted", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_bcdb69418a044bf982e1fed15c34ce63/default/dark/3.0", false)),
                            _ => None,
                        };
                        if let Some((new_name, url, is_badge)) = replacement {
                            name = new_name.to_string();
                            image = json!(url);
                            badge = is_badge;
                        } else if subs <= 0 && (name.to_lowercase().contains("chest") || name.to_lowercase().contains("dvd")) {
                            name = String::from("Ежедневный сундук с цепочкой");
                            image = Value::Null;
                        }
                    }
                    json!({
                        "id": benefit.get("id"),
                        "name": name,
                        "type": benefit.get("distributionType"),
                        "imageUrl": image,
                        "badge": badge,
                    })
                })
                .collect();
            let first_benefit_name = benefits
                .first()
                .and_then(|benefit| benefit.get("name"))
                .map(|value| text_of(Some(value)))
                .unwrap_or_default();
            let mut drop_name = text_of(drop.get("name"));
            let mut drop_note = text_of(drop.get("note"));
            if text_of(raw.get("name")).to_lowercase().contains("gtavi") {
                let mut watch_chest = false;
                if drop_name.to_lowercase().contains("dvd") {
                    drop_name = String::from("Ежедневный сундук с цепочкой");
                    drop_note = String::from("Проверяйте прогресс на Twitch");
                    watch_chest = true;
                }
                if !first_benefit_name.is_empty() && !watch_chest {
                    drop_name = first_benefit_name;
                }
            }
            json!({
                "id": drop.get("id"),
                "name": drop_name,
                "startsAt": drop.get("startAt"),
                "endsAt": drop.get("endAt"),
                "requiredMinutes": required,
                "requiredSubs": drop.get("requiredSubs").cloned().unwrap_or(json!(0)),
                "note": drop_note,
                "currentMinutes": 0,
                "remainingMinutes": required,
                "progress": 0,
                "isClaimed": false,
                "canClaim": false,
                "benefits": benefits,
            })
        })
        .collect()
    };

    json!({
        "id": raw.get("id"),
        "name": raw.get("name"),
        "status": raw.get("status").cloned().unwrap_or(json!("ACTIVE")),
        "game": {
            "slug": text_of(game.get("slug")),
            "name": game.get("name").cloned().unwrap_or(json!("Неизвестная игра")),
            "boxArtUrl": box_art_value(game.get("boxArtURL")),
        },
        "startsAt": raw.get("startAt"),
        "endsAt": raw.get("endAt"),
        "linkUrl": raw.get("accountLinkURL"),
        "reward": raw.get("rewardCampaign").cloned().unwrap_or(json!(false)),
        "webUrl": raw.get("webUrl"),
        "watchRewardIds": raw.get("watchRewardIds").cloned().unwrap_or(json!([])),
        "subRewardIds": raw.get("subRewardIds").cloned().unwrap_or(json!([])),
        "active": true,
        "upcoming": false,
        "expired": false,
        "canEarn": true,
        "selected": false,
        "farming": false,
        "local": raw.get("local").cloned().unwrap_or(json!(false)),
        "channel": raw.get("channel").cloned().unwrap_or(Value::Null),
        "drops": drops,
    })
}

const CATALOG_URL: &str = "https://raw.githubusercontent.com/SunkwiBOT/twitch-drops-api/main/drops.json";
const REWARDS_URL: &str = "https://raw.githubusercontent.com/SunkwiBOT/twitch-drops-api/main/rewards.json";
/// Тот же датасет, но обновляется раз в минуту. GitHub-зеркало отстаёт на часы,
/// поэтому новые кампании и бейджи берём здесь.
const FRESH_CATALOG_URL: &str = "https://dropsalerts.com/api/twitch/drops";
/// Без ключа сервис пускает один запрос в пять минут на адрес.
const FRESH_CATALOG_GAP: i64 = 300;
static FRESH_CATALOG_AT: Mutex<i64> = Mutex::new(0);
const REWARDS_PAGE: &str = "https://www.twitch.tv/drops/rewards";

const UPDATE_REPO: &str = "CreativeNa/dropforge-tauri";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Убираем из текста домашний каталог и имя пользователя.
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

#[tauri::command]
fn update_check() -> Value {
    log_info("Обновление: проверка версии");
    let url = format!("https://api.github.com/repos/{UPDATE_REPO}/releases/latest");
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("DropForge-Updater/1.0")
        .build()
        .new_agent();
    let response = match agent.get(&url).header("Accept", "application/vnd.github+json").call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(code)) => {
            log_warn(format!("Обновление: GitHub ответил {code}"));
            return json!({ "current": APP_VERSION, "available": false, "error": format!("GitHub ответил {code}") });
        }
        Err(error) => {
            log_warn(format!("Обновление: нет связи ({error})"));
            return json!({ "current": APP_VERSION, "available": false, "error": format!("нет связи: {error}") });
        }
    };
    let release: Value = match response.into_body().read_json() {
        Ok(value) => value,
        Err(error) => return json!({ "current": APP_VERSION, "available": false, "error": format!("плохой ответ: {error}") }),
    };
    let tag = text_of(release.get("tag_name"));
    let latest = tag.trim_start_matches('v').to_string();
    let mut asset_url = String::new();
    let mut asset_name = String::new();
    let mut asset_size = 0u64;
    let mut asset_digest = String::new();
    for asset in release.get("assets").and_then(Value::as_array).cloned().unwrap_or_default() {
        let name = text_of(asset.get("name"));
        let digest = text_of(asset.get("digest"));
        if name.starts_with("DropForge-") && name.ends_with("-win64.zip") && digest.starts_with("sha256:") {
            asset_url = text_of(asset.get("browser_download_url"));
            asset_name = name;
            asset_size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
            asset_digest = digest;
            break;
        }
    }
    let available = !latest.is_empty() && version_greater(&latest, APP_VERSION);
    log_info(format!(
        "Обновление: текущая {}, последняя {}, доступно {}",
        APP_VERSION, latest, available
    ));
    json!({
        "current": APP_VERSION,
        "latest": latest,
        "available": available,
        "notes": release.get("body").cloned().unwrap_or(Value::Null),
        "publishedAt": release.get("published_at").cloned().unwrap_or(Value::Null),
        "assetUrl": asset_url,
        "assetName": asset_name,
        "assetSize": asset_size,
        "assetDigest": asset_digest,
        "url": release.get("html_url").cloned().unwrap_or(Value::Null),
    })
}

fn powershell_path() -> std::path::PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot") {
        let candidate = std::path::PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    std::path::PathBuf::from("powershell")
}

fn updater_script() -> String {
    [
        "param([int]$AppPid, [string]$Zip, [string]$Dst, [string]$ExeName, [string]$WorkDir)",
        "$ErrorActionPreference = 'Stop'",
        "try {",
        "    try { Wait-Process -Id $AppPid -Timeout 90 -ErrorAction SilentlyContinue } catch {}",
        "    Start-Sleep -Milliseconds 700",
        "    $tmp = Join-Path $WorkDir 'extract'",
        "    Expand-Archive -LiteralPath $Zip -DestinationPath $tmp -Force",
        "    $src = Join-Path $tmp 'DropForge'",
        "    if (-not (Test-Path -LiteralPath $src)) { $src = $tmp }",
        "    Get-ChildItem $src -Force | ForEach-Object { Copy-Item $_.FullName -Destination $Dst -Recurse -Force }",
        "    $legacy = Join-Path $Dst 'DropForge.exe'",
        "    if ($ExeName -ne 'DropForge.exe' -and (Test-Path -LiteralPath $legacy)) {",
        "        Copy-Item $legacy (Join-Path $Dst $ExeName) -Force",
        "        Remove-Item $legacy -Force -ErrorAction SilentlyContinue",
        "    }",
        "} catch {",
        "    try { Set-Content -LiteralPath (Join-Path $Dst 'update-error.txt') -Value $_.Exception.Message -Encoding UTF8 } catch {}",
        "} finally {",
        "    try { Start-Process -FilePath (Join-Path $Dst $ExeName) } catch {}",
        "    Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue",
        "}",
    ].join("\n")
}

/// SHA-256 в hex: сверяем скачанный архив с digest из GitHub Release.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[tauri::command]
fn update_install(app: tauri::AppHandle, url: String, digest: Option<String>) -> Value {
    log_info(format!("Обновление: установка {url}"));
    // только релизы этого репозитория: чужой zip не должен попасть в установку
    let allowed = format!("https://github.com/{UPDATE_REPO}/releases/download/");
    if !url.starts_with(&allowed) && !url.starts_with("https://objects.githubusercontent.com/") {
        return json!({ "started": false, "error": "обновления берём только из релизов DropForge" });
    }
    let expected = digest.unwrap_or_default().trim().to_lowercase();
    let expected = expected.strip_prefix("sha256:").unwrap_or(&expected).to_string();
    if expected.len() != 64 || !expected.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return json!({ "started": false, "error": "у обновления нет контрольной суммы — установка отменена" });
    }
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => return json!({ "started": false, "error": error.to_string() }),
    };
    let exe_name = exe.file_name().and_then(|name| name.to_str()).unwrap_or("DropForge.exe").to_string();
    let dir = exe.parent().map(|path| path.to_path_buf()).unwrap_or_default();
    let work = std::env::temp_dir().join(format!(
        "dropforge-update-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    if let Err(error) = std::fs::create_dir_all(&work) {
        return json!({ "started": false, "error": error.to_string() });
    }
    let zip_path = work.join("update.zip");
    let script = work.join("update.ps1");
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(180)))
        .user_agent("DropForge-Updater/1.0")
        .build()
        .new_agent();
    let mut response = match agent.get(&url).call() {
        Ok(response) => response,
        Err(error) => return json!({ "started": false, "error": format!("скачивание: {error}") }),
    };
    let bytes = match response.body_mut().with_config().limit(64 * 1024 * 1024).read_to_vec() {
        Ok(bytes) => bytes,
        Err(error) => return json!({ "started": false, "error": format!("чтение: {error}") }),
    };
    let actual = sha256_hex(&bytes);
    if actual != expected {
        let _ = std::fs::remove_dir_all(&work);
        return json!({ "started": false, "error": "контрольная сумма не совпала — обновление отменено" });
    }
    if let Err(error) = std::fs::write(&zip_path, &bytes) {
        return json!({ "started": false, "error": error.to_string() });
    }
    if let Err(error) = std::fs::write(&script, updater_script()) {
        return json!({ "started": false, "error": error.to_string() });
    }
    let mut command = Command::new(powershell_path());
    command
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script)
        .arg("-AppPid")
        .arg(std::process::id().to_string())
        .arg("-Zip")
        .arg(&zip_path)
        .arg("-Dst")
        .arg(&dir)
        .arg("-ExeName")
        .arg(&exe_name)
        .arg("-WorkDir")
        .arg(&work);
    hide_console(&mut command);
    if let Err(error) = command.spawn() {
        let _ = std::fs::remove_dir_all(&work);
        return json!({ "started": false, "error": error.to_string() });
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(900));
        handle.exit(0);
    });
    json!({ "started": true, "script": mask_text(&script.display().to_string()) })
}

fn http_json(url: &str) -> Option<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) DropForge/1.1")
        .build()
        .new_agent();
    let response = agent.get(url).call().ok()?;
    let value: Value = response.into_body().read_json().ok()?;
    Some(value)
}

fn text_or_null(value: Option<&Value>) -> Value {
    value.cloned().unwrap_or(Value::Null)
}

/// Кампании с dropsalerts.com: поля те же, что у GitHub-фида, но данные свежие.
/// Сервис отвечает раз в пять минут, чаще не дёргаем — иначе 429.
fn fresh_catalog() -> Option<Value> {
    let now = chrono::Utc::now().timestamp();
    {
        let last = FRESH_CATALOG_AT.lock().map(|value| *value).unwrap_or(0);
        if last > 0 && now - last < FRESH_CATALOG_GAP {
            return None;
        }
    }
    if let Ok(mut last) = FRESH_CATALOG_AT.lock() {
        *last = now;
    }
    let value = match http_json(FRESH_CATALOG_URL) {
        Some(value) => value,
        None => {
            log_info("Каталог: свежий источник недоступен, беру зеркало");
            return None;
        }
    };
    let games = value.get("games").and_then(Value::as_array)?;
    if games.is_empty() {
        return None;
    }
    Some(value)
}

/// Апскейл обложки: каталог отдаёт 120x160, на карточках это мыло.
/// Twitch CDN умеет те же файлы в 600x800 — меняем суффикс размера.
fn hi_res_box_art(url: &str) -> String {
    let Some(dot) = url.rfind('.') else { return url.to_string() };
    let (head, ext) = url.split_at(dot);
    let Some(dash) = head.rfind('-') else { return url.to_string() };
    let size = &head[dash + 1..];
    let mut parts = size.split('x');
    let (Some(width), Some(height)) = (parts.next(), parts.next()) else {
        return url.to_string();
    };
    if parts.next().is_some() {
        return url.to_string();
    }
    let digits = |value: &str| !value.is_empty() && value.chars().all(|c| c.is_ascii_digit());
    if digits(width) && digits(height) {
        format!("{}-600x800{}", &head[..dash], ext)
    } else {
        url.to_string()
    }
}

fn box_art_value(value: Option<&Value>) -> Value {
    match value.and_then(Value::as_str) {
        Some(url) if !url.is_empty() => json!(hi_res_box_art(url)),
        _ => Value::Null,
    }
}

/// Приводит кампанию каталога к виду, который читает snapshot_from_profile.
fn raw_from_catalog(group: &Value, campaign: &Value) -> Value {
    let game = campaign.get("game").cloned().unwrap_or(Value::Null);
    let allow = campaign.get("allow").cloned().unwrap_or(Value::Null);
    let drops: Vec<Value> = campaign
        .get("timeBasedDrops")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(index, drop)| {
            let edges: Vec<Value> = drop
                .get("benefitEdges")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|edge| {
                    let benefit = edge.get("benefit").cloned().unwrap_or(Value::Null);
                    json!({
                        "benefit": {
                            "id": text_or_null(benefit.get("id")),
                            "name": benefit.get("name").cloned().unwrap_or(json!("Награда")),
                            "distributionType": benefit.get("distributionType").cloned().unwrap_or(json!("DIRECT_ENTITLEMENT")),
                            "imageAssetURL": benefit.get("imageAssetURL").cloned().unwrap_or(Value::Null),
                        }
                    })
                })
                .collect();
            json!({
                "id": text_or_null(drop.get("id")),
                "name": drop.get("name").cloned().unwrap_or(json!(format!("Награда {}", index + 1))),
                "startAt": text_or_null(drop.get("startAt")),
                "endAt": text_or_null(drop.get("endAt")),
                "requiredMinutesWatched": text_or_null(drop.get("requiredMinutesWatched")),
                "preconditionDrops": [],
                "benefitEdges": edges,
            })
        })
        .collect();

    json!({
        "id": text_or_null(campaign.get("id")),
        "name": text_or_null(campaign.get("name")),
        "status": campaign.get("status").cloned().unwrap_or(json!("ACTIVE")),
        "startAt": text_or_null(campaign.get("startAt")),
        "endAt": text_or_null(campaign.get("endAt")),
        "accountLinkURL": text_or_null(campaign.get("accountLinkURL")),
        "game": {
            "id": game.get("id").or_else(|| group.get("gameId")).cloned().unwrap_or(Value::Null),
            "name": game.get("displayName").or_else(|| game.get("name"))
                .or_else(|| group.get("gameDisplayName")).cloned().unwrap_or(json!("Неизвестная игра")),
            "slug": text_or_null(game.get("slug")),
            "boxArtURL": box_art_value(group.get("gameBoxArtURL")),
        },
        "allow": {
            "isEnabled": allow.get("isEnabled").and_then(Value::as_bool).unwrap_or(false),
            "channels": allow.get("channels").cloned().unwrap_or(json!([])),
        },
        "timeBasedDrops": drops,
        "suggestedChannel": Value::Null,
        "source": "catalog",
        // кампания, привязанная к нескольким каналам, — локальная
        "local": allow
            .get("channels")
            .and_then(Value::as_array)
            .map(|channels| !channels.is_empty() && channels.len() <= 5)
            .unwrap_or(false),
        "channel": allow
            .get("channels")
            .and_then(Value::as_array)
            .and_then(|channels| channels.first())
            .map(|channel| json!({ "login": channel.get("name"), "id": channel.get("id") })),
    })
}

fn raw_from_reward(campaign: &Value) -> Value {
    let groups = campaign.get("rewardGroups").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut category = groups
        .first()
        .and_then(|group| group.get("categories"))
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .cloned()
        .unwrap_or(Value::Null);
    // у GTAVI в фиде нет категории — без неё кампания выпадала и подхватывалась как «локальная»
    if category.is_null()
        && text_of(campaign.get("id")) == "b7669f9e-c69c-4a9b-a3b2-36266c1bdfc0"
    {
        category = json!({
            "id": "1867279146",
            "slug": "grand-theft-auto-vi",
            "displayName": "Grand Theft Auto VI",
        });
    }

    let mut drops = Vec::new();
    let campaign_title = text_of(campaign.get("name")).to_lowercase();
    let mut watch_reward_ids: Vec<String> = Vec::new();
    let mut sub_reward_ids: Vec<String> = Vec::new();
    for group in &groups {
        let minutes = group
            .get("unlockRequirements")
            .and_then(|req| req.get("minuteWatchedGoal"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let subs = group
            .get("unlockRequirements")
            .and_then(|req| req.get("subsGoal"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        for reward in group.get("rewards").and_then(Value::as_array).cloned().unwrap_or_default() {
            if let Some(reward_id) = reward.get("id").map(|value| text_of(Some(value))) {
                if !reward_id.is_empty() {
                    if minutes > 0.0 { watch_reward_ids.push(reward_id.clone()); }
                    if subs > 0.0 { sub_reward_ids.push(reward_id); }
                }
            }
            let image = reward
                .get("thumbnailImage")
                .and_then(|image| image.get("image1xURL"))
                .cloned()
                .unwrap_or(Value::Null);
            // бейджи приходят и как BADGE, и как QUEST_REWARD: отличаем по адресу ассета и ссылке
            let image_text = text_of(Some(&image));
            let redemption = text_of(reward.get("redemptionURL")).to_lowercase();
            let is_badge = image_text.contains("/badges/") || redemption.contains("badge");
            let reward_name = text_of(reward.get("name"));
            let mut final_name = reward_name.clone();
            let mut final_image = image.clone();
            let mut final_badge = is_badge;
            // у GTAVI «сундуки» подписок на самом деле содержат конкретные награды
            if campaign_title.contains("gtavi") && subs <= 0.0 && reward_name.to_lowercase().contains("dvd") {
                final_name = String::from("Ежедневный сундук с цепочкой (1 из 6)");
                final_image = Value::Null;
            }            // у GTAVI «сундуки» подписок на самом деле содержат конкретные награды
            if campaign_title.contains("gtavi") && subs > 0.0 {
                let is_badge_chest = reward_name.to_lowercase().contains("badge");
                let replacement: Option<(&str, &str, bool)> = match (subs as i64, is_badge_chest) {
                    (1, true) => Some(("Welcome 2 Miami", "https://static-cdn.jtvnw.net/badges/v1/1c51d343-754e-4fee-a717-ec95cafb5482/3", true)),
                    (2, true) => Some(("Scored Big", "https://static-cdn.jtvnw.net/badges/v1/2acfc5b8-7907-4b05-9b30-e211a93ffc63/3", true)),
                    (3, true) => Some(("Bleed Miami", "https://static-cdn.jtvnw.net/badges/v1/c7b8fc7d-7ebd-46e1-8f57-cc58ce51a9d1/3", true)),
                    (1, false) => Some(("BustedPlz", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_fba1756b9e5f443c9725542b78f93b11/default/dark/3.0", false)),
                    (2, false) => Some(("DinoBusted", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_a021fa5191714969829fee79badc0756/default/dark/3.0", false)),
                    (3, false) => Some(("SabaBusted", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_bcdb69418a044bf982e1fed15c34ce63/default/dark/3.0", false)),
                    _ => None,
                };
                if let Some((name, url, badge)) = replacement {
                    final_name = name.to_string();
                    final_image = json!(url);
                    final_badge = badge;
                }
            }
            let drop_minutes = if campaign_title.contains("gtavi") { 0.0 } else { minutes };
            let drop_note = if campaign_title.contains("gtavi") && subs <= 0.0 { "Проверяйте прогресс на Twitch" } else { "" };
            drops.push(json!({
                "id": text_or_null(reward.get("id")),
                "name": final_name,
                "startAt": text_or_null(campaign.get("startsAt")),
                "endAt": reward.get("earnableUntil").or_else(|| campaign.get("endsAt")).cloned().unwrap_or(Value::Null),
                "requiredMinutesWatched": drop_minutes,
                "requiredSubs": subs,
                "note": drop_note,
                "preconditionDrops": [],
                "benefitEdges": [{
                    "benefit": {
                        "id": text_or_null(reward.get("id")),
                        "name": final_name,
                        "distributionType": "QUEST_REWARD",
                        "imageAssetURL": final_image,
                        "badge": final_badge,
                    }
                }],
            }));
        }
    }

    let category_id = category.get("id").cloned().unwrap_or(Value::Null);
    json!({
        "id": text_or_null(campaign.get("id")),
        "name": text_or_null(campaign.get("name")),
        "status": campaign.get("status").cloned().unwrap_or(json!("ACTIVE")),
        "startAt": text_or_null(campaign.get("startsAt")),
        "endAt": text_or_null(campaign.get("endsAt")),
        "accountLinkURL": Value::Null,
        "game": {
            "id": category_id,
            "name": category.get("displayName").or_else(|| category.get("name")).cloned().unwrap_or(json!("Twitch")),
            "slug": text_or_null(category.get("slug")),
            "boxArtURL": if category_id.is_null() {
                Value::Null
            } else {
                json!(format!("https://static-cdn.jtvnw.net/ttv-boxart/{}_IGDB-285x380.jpg", text_of(Some(&category_id))))
            },
        },
        "allow": { "isEnabled": false, "channels": [] },
        "timeBasedDrops": drops,
        "rewardCampaign": true,
        "watchRewardIds": watch_reward_ids,
        "subRewardIds": sub_reward_ids,
        "webUrl": campaign.get("webUrl").cloned().unwrap_or(json!(REWARDS_PAGE)),
        "suggestedChannel": Value::Null,
        "source": "reward",
    })
}

fn progress_path() -> PathBuf {
    profile_dir().join("progress.json")
}

/// Минуты по каждому дропу кампании: DropCampaignDetails по кампаниям из инвентаря.
/// Награды, которые аккаунт уже получил (бейджи, дропы).
/// Полученные награды кампаний: id, тип, статус и дата.
fn earned_rewards(token: &str) -> Vec<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36")
        .build()
        .new_agent();
    let body = json!([{
        "operationName": "Inventory",
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": "8337eb8541b314040b0edde0c09c5c7a2783ba1960aa9edfbf3bac16d0fec404" } },
        "variables": { "fetchRewardCampaigns": true }
    }]);
    let response: Value = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")
        .header("Content-Type", "text/plain;charset=UTF-8")
        .header("Origin", "https://www.twitch.tv")
        .header("Authorization", &format!("OAuth {token}"))
        .send(body.to_string())
        .ok()
        .and_then(|response| response.into_body().read_json::<Value>().ok())
        .unwrap_or(Value::Null);
    response
        .get(0)
        .and_then(|item| item.get("data"))
        .and_then(|data| data.get("currentUser"))
        .and_then(|user| user.get("inventory"))
        .and_then(|inventory| inventory.get("earnedDropRewards"))
        .and_then(|earned| earned.get("edges"))
        .and_then(Value::as_array)
        .map(|edges| {
            edges
                .iter()
                .filter_map(|edge| edge.get("node"))
                .map(|node| {
                    json!({
                        "campaignId": node.get("campaign").and_then(|campaign| campaign.get("id")),
                        "itemId": node.get("item").and_then(|item| item.get("id")),
                        "name": node.get("item").and_then(|item| item.get("name")),
                        "type": node.get("item").and_then(|item| item.get("distributionType")),
                        "status": node.get("status"),
                        "earnedAt": node.get("earnedAt"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Бейджи, доступные аккаунту (в том числе полученные за кампании).
fn available_badges(token: &str) -> Vec<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36")
        .build()
        .new_agent();
    let query = "query { currentUser { availableBadges { id setID version title imageURL } } }";
    let response: Value = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")
        .header("Content-Type", "application/json")
        .header("Origin", "https://www.twitch.tv")
        .header("Authorization", &format!("OAuth {token}"))
        .send(json!({ "query": query, "variables": {} }).to_string())
        .ok()
        .and_then(|response| response.into_body().read_json::<Value>().ok())
        .unwrap_or(Value::Null);
    response
        .get("data")
        .and_then(|data| data.get("currentUser"))
        .and_then(|user| user.get("availableBadges"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn claimed_benefits(token: &str) -> Vec<String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let body = json!([{
        "operationName": "Inventory",
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": "8337eb8541b314040b0edde0c09c5c7a2783ba1960aa9edfbf3bac16d0fec404" } },
        "variables": { "fetchRewardCampaigns": false }
    }]);
    let response: Value = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")
        .header("Content-Type", "text/plain;charset=UTF-8")
        .header("Origin", "https://www.twitch.tv")
        .header("Authorization", &format!("OAuth {token}"))
        .send(body.to_string())
        .ok()
        .and_then(|response| response.into_body().read_json::<Value>().ok())
        .unwrap_or(Value::Null);
    response
        .get(0)
        .and_then(|item| item.get("data"))
        .and_then(|data| data.get("currentUser"))
        .and_then(|user| user.get("inventory"))
        .and_then(|inventory| inventory.get("gameEventDrops"))
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(item.get("id"))).collect())
        .unwrap_or_default()
}

fn refresh_progress() -> Result<Value, String> {
    let Some(token) = load_token() else {
        return Err("нужен вход в Twitch".into());
    };

    let mut drops: serde_json::Map<String, Value> = serde_json::Map::new();
    let campaigns = inventory_campaigns(&token);
    let mut campaigns_seen = 0usize;

    for campaign in &campaigns {
        let id = text_of(campaign.get("id"));
        if id.is_empty() {
            continue;
        }
        campaigns_seen += 1;
        for drop in campaign
            .get("timeBasedDrops")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let drop_id = text_of(drop.get("id"));
            if drop_id.is_empty() {
                continue;
            }
            let self_state = drop.get("self").cloned().unwrap_or(Value::Null);
            drops.insert(
                drop_id,
                json!({
                    "campaignId": id,
                    "currentMinutes": self_state.get("currentMinutesWatched").cloned().unwrap_or(json!(0)),
                    "requiredMinutes": drop.get("requiredMinutesWatched").cloned().unwrap_or(json!(0)),
                    "isClaimed": self_state.get("isClaimed").cloned().unwrap_or(json!(false)),
                    "instanceId": self_state.get("dropInstanceID").cloned().unwrap_or(Value::Null),
                }),
            );
        }
    }

    let claimed = claimed_benefits(&token);
    let earned = earned_rewards(&token);
    let profile_badges = available_badges(&token);
    let payload = json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "campaigns": campaigns_seen,
        "drops": drops,
        "claimedBenefits": claimed,
        "earnedRewards": earned,
        "availableBadges": profile_badges,
    });
    std::fs::create_dir_all(profile_dir()).ok();
    std::fs::write(
        progress_path(),
        serde_json::to_string(&payload).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    // инвентарь перечитан — набор глобальных дропов больше не актуален
    reset_global_drops();
    Ok(payload)
}

/// Убирает из очереди игры, у которых больше нет активных кампаний:
/// иначе у завершившихся дропсов остаётся «призрак» в настройках навсегда.
fn campaign_ends_at(campaign: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    ["endAt", "endsAt"].iter().find_map(|key| {
        campaign
            .get(*key)
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|at| at.with_timezone(&chrono::Utc))
    })
}

fn prune_queue(campaigns: &[Value]) {
    let mut active: std::collections::HashSet<String> = std::collections::HashSet::new();
    for campaign in campaigns {
        let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        if !slug.is_empty() {
            active.insert(slug);
        }
    }
    let mut settings = load_settings();
    let queued: Vec<String> = settings
        .get("games")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(Some(item))).collect())
        .unwrap_or_default();
    // Каталог мог прийти неполным (сеть, пагинация, регион). Удаляем игру только
    // если в прошлом кеше у неё были кампании и все они уже закончились; иначе
    // отсутствие в текущем ответе ничего не доказывает — очередь не трогаем.
    let previous: Vec<Value> = read_json(profile_dir().join("catalog-cache.json"))
        .and_then(|cache| cache.get("campaigns").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let now = chrono::Utc::now();
    let stale: Vec<String> = queued
        .iter()
        .filter(|slug| !slug.is_empty() && !active.contains(*slug))
        .filter(|slug| {
            let known: Vec<&Value> = previous
                .iter()
                .filter(|campaign| {
                    text_of(campaign.get("game").and_then(|game| game.get("slug"))) == **slug
                })
                .collect();
            !known.is_empty()
                && known.iter().all(|campaign| {
                    campaign_ends_at(campaign).map(|end| end <= now).unwrap_or(false)
                })
        })
        .cloned()
        .collect();
    if stale.is_empty() {
        return;
    }
    let kept: Vec<String> = queued
        .into_iter()
        .filter(|slug| !stale.contains(slug))
        .collect();
    settings["games"] = json!(kept);
    let _ = save_settings(&settings);
    for slug in stale {
        push_log(
            "info",
            format!("Очередь: {slug} убрана — активных кампаний больше нет"),
        );
    }
}

fn refresh_catalog() -> Result<Value, String> {
    if !is_logged_in() {
        return Err("нет активного входа".to_string());
    }
    let fresh = fresh_catalog();
    let drops = http_json(CATALOG_URL).unwrap_or(Value::Null);
    if drops.is_null() && fresh.is_none() {
        return Err("каталог недоступен".to_string());
    }
    let rewards = http_json(REWARDS_URL).unwrap_or(Value::Null);

    let mut campaigns: Vec<Value> = Vec::new();
    // свежий источник идёт первым: при совпадении он перекрывает отставшее зеркало
    for source in [fresh.as_ref(), Some(&drops)].into_iter().flatten() {
        for group in source.get("games").and_then(Value::as_array).cloned().unwrap_or_default() {
            for campaign in group.get("rewards").and_then(Value::as_array).cloned().unwrap_or_default() {
                if campaign.get("status").and_then(Value::as_str) == Some("EXPIRED") {
                    continue;
                }
                let raw = raw_from_catalog(&group, &campaign);
                // в самом фиде бывают одинаковые кампании с разными id — оставляем одну
                let raw_name = text_of(raw.get("name")).to_lowercase();
                let raw_slug = text_of(raw.get("game").and_then(|game| game.get("slug")));
                let raw_end = text_of(raw.get("endAt"));
                let duplicate = campaigns.iter().any(|item| {
                    text_of(item.get("name")).to_lowercase() == raw_name
                        && text_of(item.get("game").and_then(|game| game.get("slug"))) == raw_slug
                        && text_of(item.get("endAt")) == raw_end
                });
                if duplicate {
                    continue;
                }
                campaigns.push(raw);
            }
        }
    }
    for campaign in rewards.get("campaigns").and_then(Value::as_array).cloned().unwrap_or_default() {
        if campaign.get("status").and_then(Value::as_str) == Some("EXPIRED") {
            continue;
        }
        let raw = raw_from_reward(&campaign);
        let has_slug = raw
            .get("game")
            .and_then(|game| game.get("slug"))
            .map(|slug| !text_of(Some(slug)).is_empty())
            .unwrap_or(false);
        if has_slug {
            campaigns.push(raw);
        }
    }

    // кампании из инвентаря: их может не быть в публичном каталоге
    if let Some(token) = load_token() {
        for campaign in inventory_campaigns(&token) {
            if campaign.get("status").and_then(Value::as_str) == Some("EXPIRED") {
                continue;
            }
            let mut raw = raw_from_catalog(&Value::Null, &campaign);
            let slug = raw.get("game").and_then(|game| game.get("slug")).map(|slug| text_of(Some(slug))).unwrap_or_default();
            if slug.is_empty() {
                continue;
            }
            // та же кампания уже могла прийти из публичного каталога — не плодим копии
            let raw_name = text_of(raw.get("name")).to_lowercase();
            let raw_end = text_of(raw.get("endAt"));
            let duplicate = campaigns.iter().any(|item| {
                text_of(item.get("name")).to_lowercase() == raw_name
                    && text_of(item.get("game").and_then(|game| game.get("slug"))) == slug
                    && text_of(item.get("endAt")) == raw_end
            });
            if duplicate {
                continue;
            }
            // у кампаний из инвентаря часто нет обложки и названия игры — берём у известной кампании
            let missing_art = text_of(raw.get("game").and_then(|game| game.get("boxArtURL"))).is_empty();
            let missing_name = text_of(raw.get("game").and_then(|game| game.get("name"))).is_empty();
            if missing_art || missing_name {
                let donor = campaigns.iter().find(|item| {
                    text_of(item.get("game").and_then(|game| game.get("slug"))) == slug
                        && !text_of(item.get("game").and_then(|game| game.get("boxArtURL"))).is_empty()
                });
                if let Some(donor) = donor {
                    let art = donor.get("game").and_then(|game| game.get("boxArtURL")).cloned().unwrap_or(Value::Null);
                    let name = donor.get("game").and_then(|game| game.get("name")).cloned().unwrap_or(Value::Null);
                    if let Some(game) = raw.get_mut("game").and_then(Value::as_object_mut) {
                        if missing_art && !art.is_null() {
                            game.insert("boxArtURL".into(), art);
                        }
                        if missing_name && !name.is_null() {
                            game.insert("name".into(), name);
                        }
                    }
                }
            }
            let id = text_of(raw.get("id"));
            let known = campaigns.iter().any(|item| text_of(item.get("id")) == id);
            if !known {
                campaigns.push(raw);
            }
        }

        // локальные дропсы каналов, которые добавил пользователь
        for campaign in local_campaigns(&token) {
            let id = text_of(campaign.get("id"));
            if id.is_empty() {
                continue;
            }
            // кампания могла уже прийти из инвентаря — локальная версия точнее
            // (полный список дропов канала и обложка кампании)
            // не затираем каталожную/наградную версию: у неё бывают свои дропы и бейджи,
            // поэтому локальная копия живёт рядом с отдельным id
            // если такая кампания уже есть в глобальном каталоге — это не «локальная»,
            // а канальная версия глобальной: в локальные её не показываем
            let local_name = text_of(campaign.get("name")).to_lowercase();
            let duplicate_global = campaigns.iter().any(|item| {
                let global_id = text_of(item.get("id"));
                let global_name = text_of(item.get("name")).to_lowercase();
                global_id == id || (!global_name.is_empty() && global_name == local_name)
            });
            if duplicate_global {
                continue;
            }
            campaigns.push(campaign);
        }
    }

    // источники отдают не всё сразу: GitHub отстаёт на часы, dropsalerts лимитирует.
    // Кампании из прошлого кеша, которых нет в новом сборе, не теряем.
    if let Ok(text) = std::fs::read_to_string(profile_dir().join("catalog-cache.json")) {
        if let Ok(previous) = serde_json::from_str::<Value>(&text) {
            for campaign in previous.get("campaigns").and_then(Value::as_array).cloned().unwrap_or_default() {
                if campaign.get("local").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if campaign.get("status").and_then(Value::as_str) == Some("EXPIRED") {
                    continue;
                }
                let id = text_of(campaign.get("id"));
                if id.is_empty() || campaigns.iter().any(|item| text_of(item.get("id")) == id) {
                    continue;
                }
                let ended = campaign
                    .get("endAt")
                    .and_then(Value::as_str)
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                    .map(|value| value.with_timezone(&chrono::Utc) < chrono::Utc::now())
                    .unwrap_or(false);
                if ended {
                    continue;
                }
                campaigns.push(campaign);
            }
        }
    }

    log_info(format!(
        "Каталог: {} кампаний, {}",
        campaigns.len(),
        if fresh.is_some() { "свежий источник" } else { "зеркало" }
    ));

    let _ = refresh_progress();

    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|span| span.as_secs())
        .unwrap_or(0);
    let _ = at;
    // каталог только что пришёл из сети — можно почистить очередь от завершившихся игр
    prune_queue(&campaigns);
    let cache = json!({ "at": chrono::Utc::now().to_rfc3339(), "campaigns": campaigns });
    let dir = profile_dir();
    std::fs::create_dir_all(&dir).ok();
    std::fs::write(
        dir.join("catalog-cache.json"),
        serde_json::to_string(&cache).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    Ok(cache)
}

const DEVICE_CLIENT_ID: &str = "ue6666qo983tsx6so1t0vnawi233wa";
const DEVICE_UA: &str = "Mozilla/5.0 (Linux; Android 7.1; Smart Box C1) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn device_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent(DEVICE_UA)
        .build()
        .new_agent()
}

/// Запрос кода устройства: Twitch выдаёт код и ссылку активации.
fn device_start() -> Result<Value, String> {
    let body = format!(
        "client_id={}&scopes={}",
        url_encode(DEVICE_CLIENT_ID),
        url_encode("user:read:follows")
    );
    let response = device_agent()
        .post("https://id.twitch.tv/oauth2/device")
        .header("Client-Id", DEVICE_CLIENT_ID)
        .header("Origin", "https://android.tv.twitch.tv")
        .header("Referer", "https://android.tv.twitch.tv/")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body)
        .map_err(|error| format!("Twitch не выдал код устройства: {error}"))?;
    let value: Value = response
        .into_body()
        .read_json()
        .map_err(|error| format!("ответ Twitch не разобран: {error}"))?;
    if value.get("device_code").is_none() {
        return Err(format!("Twitch ответил без кода: {value}"));
    }
    let user_code = text_of(value.get("user_code"));
    let uri = text_of(value.get("verification_uri"));
    let activation = if uri.contains("device-code=") {
        uri
    } else {
        format!("{uri}{}device-code={}", if uri.contains('?') { "&" } else { "?" }, url_encode(&user_code))
    };
    Ok(json!({
        "userCode": user_code,
        "uri": activation,
        "expiresIn": value.get("expires_in").cloned().unwrap_or(json!(1800)),
        "deviceCode": value.get("device_code").cloned().unwrap_or(Value::Null),
        "interval": value.get("interval").cloned().unwrap_or(json!(5)),
    }))
}

/// Ждём подтверждения в браузере и забираем токен.
fn device_poll(started: Value) -> Result<String, String> {
    let device_code = text_of(started.get("deviceCode"));
    let expires = started.get("expiresIn").and_then(Value::as_u64).unwrap_or(1800);
    let mut interval = started.get("interval").and_then(Value::as_u64).unwrap_or(5).max(1);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(expires);

    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_secs(interval));
        let body = format!(
            "client_id={}&device_code={}&grant_type={}",
            url_encode(DEVICE_CLIENT_ID),
            url_encode(&device_code),
            url_encode("urn:ietf:params:oauth:grant-type:device_code"),
        );
        let response = device_agent()
            .post("https://id.twitch.tv/oauth2/token")
            .header("Client-Id", DEVICE_CLIENT_ID)
            .header("Origin", "https://android.tv.twitch.tv")
            .header("Referer", "https://android.tv.twitch.tv/")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body);

        let value: Value = match response {
            Ok(response) => response.into_body().read_json().unwrap_or(Value::Null),
            Err(ureq::Error::StatusCode(_)) => Value::Null,
            Err(_) => Value::Null,
        };
        if let Some(token) = value.get("access_token").and_then(Value::as_str) {
            return Ok(token.to_string());
        }
        let message = text_of(value.get("message"));
        if message.to_lowercase().contains("slow") {
            interval = (interval + 2).min(30);
        } else if message.to_lowercase().contains("expired") {
            break;
        }
    }
    Err("Код истёк — попробуйте снова".into())
}

fn auth_path() -> PathBuf {
    profile_dir().join("tauri-auth.json")
}

#[cfg(windows)]
fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};
    use windows_sys::Win32::Foundation::LocalFree;

    let mut input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let result = unsafe {
        if protect {
            CryptProtectData(&mut input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut output)
        } else {
            CryptUnprotectData(&mut input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut output)
        }
    };
    if result == 0 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe { LocalFree(output.pbData as *mut core::ffi::c_void) };
    Some(bytes)
}

#[cfg(not(windows))]
fn dpapi(data: &[u8], _protect: bool) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some((byte - b'A') as u32),
            b'a'..=b'z' => Some((byte - b'a' + 26) as u32),
            b'0'..=b'9' => Some((byte - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        let v = value(byte)?;
        buffer = (buffer << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn validate_token(token: &str) -> Option<(String, String, String)> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let response: Value = agent
        .get("https://id.twitch.tv/oauth2/validate")
        .header("Authorization", &format!("OAuth {token}"))
        .call()
        .ok()?
        .into_body()
        .read_json()
        .ok()?;
    Some((
        text_of(response.get("login")),
        text_of(response.get("user_id")),
        text_of(response.get("client_id")),
    ))
}

fn fetch_avatar(token: &str, login: &str) -> Option<String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let url = format!(
        "https://api.twitch.tv/helix/users?login={}",
        url_encode(&login.to_lowercase())
    );
    let response: Value = agent
        .get(&url)
        .header("Client-Id", &auth_client_id())
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .ok()?
        .into_body()
        .read_json()
        .ok()?;
    response
        .get("data")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|user| user.get("profile_image_url"))
        .map(|value| text_of(Some(value)))
        .filter(|value| !value.is_empty())
}

fn store_avatar(url: &str) {
    let Some(mut payload) = read_json(auth_path()) else { return };
    if let Some(object) = payload.as_object_mut() {
        object.insert("avatarUrl".into(), json!(url));
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            let _ = write_atomic(auth_path(), text);
        }
    }
}

fn save_token(token: &str) -> Option<(String, String)> {
    let (login, user_id, client_id) = validate_token(token)?;
    let protected = dpapi(token.as_bytes(), true)?;
    let mut payload = json!({
        "token": format!("enc:{}", base64_encode(&protected)),
        "login": login,
        "userId": user_id,
        "clientId": client_id,
        "savedAt": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|span| span.as_secs()).unwrap_or(0),
    });
    std::fs::create_dir_all(profile_dir()).ok();
    write_atomic(auth_path(), serde_json::to_string_pretty(&payload).ok()?).ok()?;
    let login_for_avatar = text_of(payload.get("login"));
    if let Some(avatar) = fetch_avatar(token, &login_for_avatar) {
        if let Some(object) = payload.as_object_mut() {
            object.insert("avatarUrl".into(), json!(avatar));
        }
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            let _ = write_atomic(auth_path(), text);
        }
    }
    // Кэш авторизации мог запомнить пустое состояние до входа — обновляем его.
    set_auth_state(payload.clone());
    Some((text_of(payload.get("login")), text_of(payload.get("userId"))))
}

fn is_logged_in() -> bool {
    let auth = auth_state();
    auth.get("token").is_some() || load_token().is_some()
}

fn load_token() -> Option<String> {
    let raw = read_json(auth_path())?;
    let encoded = text_of(raw.get("token"));
    let encoded = encoded.strip_prefix("enc:")?;
    let bytes = base64_decode(encoded)?;
    let plain = dpapi(&bytes, false)?;
    String::from_utf8(plain).ok()
}

/* --------------------------------------------------- локальные дропсы канала */

const HASH_AVAILABLE_DROPS: &str =
    "782dad0f032942260171d2d80a654f88bdd0c5a9dddc392e9bc92218a0f42d20";
const DEVICE_CLIENT: &str = "ue6666qo983tsx6so1t0vnawi233wa";

/// Client-Id, с которым выдан токен: нужен для Helix.
fn auth_client_id() -> String {
    let id = read_json(auth_path())
        .map(|value| text_of(value.get("clientId")))
        .unwrap_or_default();
    if id.is_empty() {
        DEVICE_CLIENT.to_string()
    } else {
        id
    }
}

fn channel_is_live(login: &str) -> bool {
    let Some(token) = load_token() else { return false };
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(10)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let url = format!(
        "https://api.twitch.tv/helix/streams?user_login={}",
        login.to_lowercase()
    );
    let Some(response) = agent
        .get(&url)
        .header("Client-Id", &auth_client_id())
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .ok()
    else {
        return false;
    };
    let Some(value) = response.into_body().read_json::<Value>().ok() else {
        return false;
    };
    value
        .get("data")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty())
        .unwrap_or(false)
}

fn channel_id_by_login(login: &str) -> Option<String> {
    let token = load_token()?;
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let url = format!(
        "https://api.twitch.tv/helix/users?login={}",
        url_encode(&login.to_lowercase())
    );
    let response: Value = agent
        .get(&url)
        .header("Client-Id", &auth_client_id())
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .ok()?
        .into_body()
        .read_json()
        .ok()?;
    let id = response
        .get("data")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .map(|user| text_of(user.get("id")))
        .unwrap_or_default();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

/// Дропсы, доступные конкретному каналу (включая локальные кампании канала).
fn available_drops(token: &str, channel_id: &str) -> Vec<Value> {
    let data = gql_value(
        token,
        "DropsHighlightService_AvailableDrops",
        HASH_AVAILABLE_DROPS,
        json!({ "channelID": channel_id }),
    )
    .unwrap_or(Value::Null);
    data.get("channel")
        .and_then(|channel| channel.get("viewerDropCampaigns"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn local_channel() -> Option<String> {
    let settings = load_settings();
    let single = settings
        .get("localChannel")
        .map(|value| text_of(Some(value)))
        .unwrap_or_default();
    if !single.is_empty() {
        return Some(single.to_lowercase());
    }
    // совместимость со старым списком каналов
    settings
        .get("localChannels")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .map(|value| text_of(Some(value)).to_lowercase())
        .filter(|value| !value.is_empty())
}

/// Приводит локальную кампанию канала к виду, который читает snapshot_from_profile.
fn raw_from_local(login: &str, channel_id: &str, campaign: &Value) -> Value {
    let game = campaign.get("game").cloned().unwrap_or(Value::Null);
    let drops: Vec<Value> = campaign
        .get("timeBasedDrops")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()

        .map(|drop| {
            let required = drop
                .get("requiredMinutesWatched")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let benefits: Vec<Value> = drop
                .get("benefitEdges")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|edge| edge.get("benefit"))
                .map(|benefit| {
                    let mut name = text_of(benefit.get("name"));
                    let mut image = benefit.get("imageAssetURL").cloned().unwrap_or(Value::Null);
                    let mut badge = benefit.get("badge").and_then(Value::as_bool).unwrap_or(false);
                    if text_of(campaign.get("name")).to_lowercase().contains("gtavi") {
                        let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                        let is_badge_chest = name.to_lowercase().contains("badge") || badge;
                        let replacement: Option<(&str, &str, bool)> = match (subs, is_badge_chest) {
                            (1, true) => Some(("Welcome 2 Miami", "https://static-cdn.jtvnw.net/badges/v1/1c51d343-754e-4fee-a717-ec95cafb5482/3", true)),
                            (2, true) => Some(("Scored Big", "https://static-cdn.jtvnw.net/badges/v1/2acfc5b8-7907-4b05-9b30-e211a93ffc63/3", true)),
                            (3, true) => Some(("Bleed Miami", "https://static-cdn.jtvnw.net/badges/v1/c7b8fc7d-7ebd-46e1-8f57-cc58ce51a9d1/3", true)),
                            (1, false) => Some(("BustedPlz", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_fba1756b9e5f443c9725542b78f93b11/default/dark/3.0", false)),
                            (2, false) => Some(("DinoBusted", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_a021fa5191714969829fee79badc0756/default/dark/3.0", false)),
                            (3, false) => Some(("SabaBusted", "https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_bcdb69418a044bf982e1fed15c34ce63/default/dark/3.0", false)),
                            _ => None,
                        };
                        if let Some((new_name, url, is_badge)) = replacement {
                            name = new_name.to_string();
                            image = json!(url);
                            badge = is_badge;
                        }
                    }
                    json!({
                        "id": benefit.get("id"),
                        "name": name,
                        "type": benefit.get("distributionType"),
                        "imageUrl": image,
                        "badge": badge,
                    })
                })
                .collect();
            let first_benefit_name = benefits
                .first()
                .and_then(|benefit| benefit.get("name"))
                .map(|value| text_of(Some(value)))
                .unwrap_or_default();
            let mut drop_name = text_of(drop.get("name"));
            let mut drop_note = text_of(drop.get("note"));
            if text_of(campaign.get("name")).to_lowercase().contains("gtavi") {
                let mut watch_chest = false;
                if drop_name.to_lowercase().contains("dvd") {
                    drop_name = String::from("Ежедневный сундук с цепочкой");
                    drop_note = String::from("Проверяйте прогресс на Twitch");
                    watch_chest = true;
                }
                if !first_benefit_name.is_empty() && !watch_chest {
                    drop_name = first_benefit_name;
                }
            }
            json!({
                "id": drop.get("id"),
                "name": drop_name,
                "startsAt": drop.get("startAt"),
                "endsAt": drop.get("endAt"),
                "requiredMinutes": required,
                "requiredSubs": drop.get("requiredSubs").cloned().unwrap_or(json!(0)),
                "note": drop_note,
                "currentMinutes": 0,
                "remainingMinutes": required,
                "progress": 0,
                "isClaimed": false,
                "canClaim": false,
                "benefits": benefits,
            })
        })
        .collect();

    let game_name = text_of(game.get("name"));
    let game_name = if game_name.is_empty() || game_name == "Special Events" {
        text_of(campaign.get("name"))
    } else {
        game_name
    };
    json!({
        "id": campaign.get("id"),
        "name": campaign.get("name"),
        "status": "ACTIVE",
        "imageURL": campaign.get("imageURL"),
        "game": {
            "id": game.get("id"),
            "name": game_name,
            "slug": format!("local:{login}"),
            "boxArtURL": campaign.get("imageURL"),
        },
        "allow": { "isEnabled": true, "channels": [{ "id": channel_id, "name": login }] },
        "timeBasedDrops": drops,
        "suggestedChannel": Value::Null,
        "source": "local",
        "local": true,
        "channel": { "login": login, "id": channel_id },
        "startAt": campaign.get("startAt"),
        "endAt": campaign.get("endAt"),
    })
}

/// Кампании всех каналов из settings.localChannels.
fn local_campaigns(token: &str) -> Vec<Value> {
    let Some(login) = local_channel() else {
        return Vec::new();
    };
    let Some(channel_id) = channel_id_by_login(&login) else {
        return Vec::new();
    };
    available_drops(token, &channel_id)
        .iter()
        .map(|campaign| raw_from_local(&login, &channel_id, campaign))
        .collect()
}

/// Обновляет только локальные кампании в кэше — без полной перезагрузки каталога.
fn refresh_local_into_cache(token: &str) -> usize {
    let path = profile_dir().join("catalog-cache.json");
    let mut cache = read_json(path.clone()).unwrap_or_else(|| json!({ "campaigns": [] }));
    let mut campaigns: Vec<Value> = cache
        .get("campaigns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    campaigns.retain(|item| item.get("source").and_then(Value::as_str) != Some("local"));
    let local = local_campaigns(token);
    let found = local.len();
    for campaign in local {
        let id = text_of(campaign.get("id"));
        match campaigns
            .iter()
            .position(|item| text_of(item.get("id")) == id)
        {
            Some(position) => campaigns[position] = campaign,
            None => campaigns.push(campaign),
        }
    }
    cache["campaigns"] = json!(campaigns);
    let _ = std::fs::write(path, serde_json::to_string(&cache).unwrap_or_default());
    found
}

fn inventory_campaigns(token: &str) -> Vec<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let body = json!([{
        "operationName": "Inventory",
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": "8337eb8541b314040b0edde0c09c5c7a2783ba1960aa9edfbf3bac16d0fec404" } },
        "variables": { "fetchRewardCampaigns": false }
    }]);
    let response: Value = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")
        .header("Content-Type", "text/plain;charset=UTF-8")
        .header("Origin", "https://www.twitch.tv")
        .header("Authorization", &format!("OAuth {token}"))
        .send(body.to_string())
        .ok()
        .and_then(|response| response.into_body().read_json::<Value>().ok())
        .unwrap_or(Value::Null);
    response
        .get(0)
        .and_then(|item| item.get("data"))
        .and_then(|data| data.get("currentUser"))
        .and_then(|user| user.get("inventory"))
        .and_then(|inventory| inventory.get("dropCampaignsInProgress"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

use std::process::{Child, Command};
use std::sync::Mutex;

struct MinerState {
    child: Mutex<Option<Child>>,
    pubsub: Mutex<Option<Child>>,
    status: Mutex<Value>,
}

struct TrayHolder(Mutex<Option<tauri::tray::TrayIcon>>);

static GAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// id дропов, которые принадлежат глобальным кампаниям: по ним отличаем
/// настоящую локальную кампанию канала от обычного дропа.
static GLOBAL_DROPS: Mutex<Option<(std::time::Instant, std::collections::HashSet<String>)>> =
    Mutex::new(None);
static GAME_INDEX: Mutex<usize> = Mutex::new(0);
static STOPPING: Mutex<bool> = Mutex::new(false);
static WATCH_GEN: Mutex<u64> = Mutex::new(0);
static LAST_TICK: Mutex<Option<std::time::Instant>> = Mutex::new(None);
static WATCHDOG_EVENTS: Mutex<Vec<std::time::Instant>> = Mutex::new(Vec::new());
static PUBSUB_EVENTS: Mutex<Vec<std::time::Instant>> = Mutex::new(Vec::new());
static CHILD: Mutex<Option<Child>> = Mutex::new(None);
static STREAK_CHILD: Mutex<Option<Child>> = Mutex::new(None);
static STREAK_ACTIVE: Mutex<Value> = Mutex::new(Value::Null);
static STREAK_PENDING_AT: Mutex<i64> = Mutex::new(0);
static STREAK_DATA: Mutex<()> = Mutex::new(());
static LAST_DURATION_SECS: Mutex<u64> = Mutex::new(0);
static STREAK_GEN: Mutex<u64> = Mutex::new(0);
static STATUS: Mutex<Value> = Mutex::new(Value::Null);
static LOGS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static SETTINGS_ERROR: Mutex<Option<String>> = Mutex::new(None);
static DEVICE: Mutex<Value> = Mutex::new(Value::Null);
static AUTH_CACHE: Mutex<Option<Value>> = Mutex::new(None);

fn pubsub_exe() -> Option<std::path::PathBuf> {
    if let Some(path) = debug_env("DROPFORGE_PUBSUB_EXE") {
        let candidate = std::path::PathBuf::from(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("pubsub-svc").join("dropforge-pubsub-svc.exe"));
            candidates.push(dir.join("native").join("pubsub-svc").join("dropforge-pubsub-svc.exe"));
            candidates.push(dir.join("resources").join("pubsub-svc").join("dropforge-pubsub-svc.exe"));
            candidates.push(dir.join("dropforge-pubsub-svc.exe"));
        }
    }
    if let Some(found) = candidates.into_iter().find(|candidate| candidate.is_file()) {
        return Some(found);
    }
    let dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|path| path.to_path_buf()))?;
    find_service_exe(&dir.join("_up_"), "dropforge-pubsub-svc.exe", 6)
}

/// Кампания идёт прямо сейчас (учёт объявленных заранее и уже закрытых).
fn campaign_active(campaign: &Value, now: chrono::DateTime<chrono::Utc>) -> bool {
    let moment = |key: &str| {
        campaign
            .get(key)
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc))
    };
    let started = moment("startsAt")
        .or_else(|| moment("startAt"))
        .map(|value| value <= now)
        .unwrap_or(true);
    let ended = moment("endsAt")
        .or_else(|| moment("endAt"))
        .map(|value| value <= now)
        .unwrap_or(false);
    started && !ended
}

/// Первый бесплатный неполученный бейдж, который можно фармить.
fn first_badge_target() -> Option<(String, String)> {
    let snapshot = snapshot_from_profile();
    let badges = snapshot.get("badges")?.as_array()?.clone();
    // что уже есть в профиле — нужно для проверки эволюций
    let progress = read_json(progress_path()).unwrap_or(Value::Null);
    let mut owned: std::collections::HashSet<String> = progress
        .get("availableBadges")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(item.get("title"))).collect())
        .unwrap_or_default();
    if let Some(items) = progress.get("earnedRewards").and_then(Value::as_array) {
        for item in items {
            owned.insert(text_of(item.get("name")));
        }
    }
    let now = chrono::Utc::now();
    for badge in badges {
        // available уже учитывает: платный ли, есть ли минуты, доступна ли
        // эволюция, не заблокирована ли платными дропами и стартовала ли кампания
        let available = badge.get("available").and_then(Value::as_bool).unwrap_or(false);
        let local = badge.get("local").and_then(Value::as_bool).unwrap_or(false);
        // уже получен — второй раз не фармим
        let claimed = badge.get("claimed").and_then(Value::as_bool).unwrap_or(false)
            || owned.contains(&text_of(badge.get("name")));
        if !available || local || claimed {
            continue;
        }
        // кампания уже закончилась — фармить бессмысленно
        let expired = badge
            .get("endsAt")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc) < now)
            .unwrap_or(false);
        if expired {
            continue;
        }
        // эволюция без нужного покемона недостижима
        let name = text_of(badge.get("name"));
        if let Some(required) = evolution_prereq(&name) {
            if !owned.contains(required) {
                continue;
            }
        }
        let slug = text_of(badge.get("gameSlug"));
        if slug.is_empty() {
            continue;
        }
        let name = text_of(badge.get("name"));
        return Some((slug, name));
    }
    None
}

/// Есть ли в игре что фармить прямо сейчас: доступный и ещё не полученный бейдж.
/// Нужно, чтобы после получения награды не продолжать смотреть канал, у которого
/// прогресс уже обнулился.
fn farm_target_available(slug: &str) -> bool {
    snapshot_from_profile()
        .get("badges")
        .and_then(Value::as_array)
        .map(|items| {
            items.iter().any(|badge| {
                text_of(badge.get("gameSlug")) == slug
                    && badge.get("available").and_then(Value::as_bool).unwrap_or(false)
                    && !badge.get("claimed").and_then(Value::as_bool).unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Если вотчер жив, но тиков нет — перезапускаем (не больше 3 раз за 10 минут).
fn start_watchdog(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
        let running = STATUS
            .lock()
            .unwrap()
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !running {
            continue;
        }
        let idle = LAST_TICK
            .lock()
            .unwrap()
            .map(|at| at.elapsed())
            .unwrap_or_default();
        if idle < std::time::Duration::from_secs(180) {
            continue;
        }
        let allowed = {
            let mut events = WATCHDOG_EVENTS.lock().unwrap();
            events.retain(|at| at.elapsed() < std::time::Duration::from_secs(600));
            if events.len() >= 3 {
                false
            } else {
                events.push(std::time::Instant::now());
                true
            }
        };
        if !allowed {
            continue;
        }
        let games = GAMES.lock().unwrap().clone();
        let index = *GAME_INDEX.lock().unwrap();
        let slug = games
            .get(index % games.len().max(1))
            .cloned()
            .unwrap_or_default();
        push_log("warn", format!("Вотчер молчит {} с — перезапускаю", idle.as_secs()));
        stop_miner();
        std::thread::sleep(std::time::Duration::from_secs(2));
        *STOPPING.lock().unwrap() = false;
        let _ = start_miner(Some(app.clone()), &slug);
        *LAST_TICK.lock().unwrap() = Some(std::time::Instant::now());
        let _ = app.emit("state", snapshot_from_profile());
    });
}

/// PubSub-процесс мог завершиться сам (падение, закрытый stdin) — поднимаем
/// его обратно, иначе живые события Twitch пропадают до перезапуска приложения.
fn start_pubsub_watchdog(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
        let Some(token) = load_token() else { continue };
        let user_id = read_json(auth_path())
            .and_then(|value| value.get("userId").cloned())
            .map(|value| text_of(Some(&value)))
            .unwrap_or_default();
        if user_id.is_empty() {
            continue;
        }
        let state = app.state::<MinerState>();
        let problem: Option<String> = {
            let mut guard = state.pubsub.lock().unwrap();
            match guard.as_mut() {
                None => Some(String::from("процесс не запущен")),
                Some(child) => match child.try_wait() {
                    Ok(None) => None,
                    Ok(Some(status)) => {
                        guard.take();
                        Some(match status.code() {
                            Some(code) => format!("код {code}"),
                            None => String::from("завершился"),
                        })
                    }
                    Err(error) => {
                        guard.take();
                        Some(format!("ошибка опроса: {error}"))
                    }
                },
            }
        };
        let Some(reason) = problem else { continue };
        let allowed = {
            let mut events = PUBSUB_EVENTS.lock().unwrap();
            events.retain(|at| at.elapsed() < std::time::Duration::from_secs(600));
            if events.len() >= 3 {
                false
            } else {
                events.push(std::time::Instant::now());
                true
            }
        };
        if !allowed {
            continue;
        }
        push_log("warn", format!("pubsub-svc остановился ({reason}) — перезапускаю"));
        start_pubsub(app.clone(), state.inner(), token, user_id);
    });
}

fn start_background(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut last_refresh = std::time::Instant::now() - std::time::Duration::from_secs(3600);
        // суточный догон балансов: если старт стрима мы не поймали
        let mut last_balance = std::time::Instant::now() - std::time::Duration::from_secs(86400);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            // кандидаты в локальные кампании: подтверждаем или отбрасываем
            streak_resolve_local_drops();
            if last_balance.elapsed() >= std::time::Duration::from_secs(30 * 60) {
                last_balance = std::time::Instant::now();
                streak_touch_balances(2);
            }
            // бейдж получен — смотреть дальше нечего: Twitch обнуляет прогресс
            // такого дропа, и карточка выглядит так, будто фарм начался заново
            let farm_running = STATUS
                .lock()
                .unwrap()
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let farm_queue_empty = load_settings()
                .get("games")
                .and_then(Value::as_array)
                .map(|items| items.is_empty())
                .unwrap_or(true);
            if farm_running && farm_queue_empty {
                let farm_slug = text_of(STATUS.lock().unwrap().get("game"));
                if !farm_slug.is_empty() && !farm_slug.starts_with("local:") && !farm_target_available(&farm_slug) {
                    push_log(
                        "info",
                        format!("Фарм: в {farm_slug} награда получена — останавливаюсь"),
                    );
                    stop_miner();
                    if let Some((slug, name)) = first_badge_target() {
                        push_log("info", format!("Беру бесплатный бейдж: {name}"));
                        let _ = start_miner(Some(app.clone()), &slug);
                    }
                }
            }
            let refresh_minutes = load_settings()
                .get("refreshMinutes")
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .max(1);
            if last_refresh.elapsed() < std::time::Duration::from_secs(refresh_minutes * 60) {
                continue;
            }
            last_refresh = std::time::Instant::now();
            let refreshed = refresh_catalog();
            let settings = read_json(profile_dir().join("settings.json")).unwrap_or(Value::Null);
            let auto_claim = settings.get("autoClaim").and_then(Value::as_bool).unwrap_or(true);
            if auto_claim && refreshed.is_ok() {
                let result = claim_all();
                let _ = app.emit("log", json!({
                    "at": "",
                    "level": "info",
                    "message": format!("Автоклейм: {}", result)
                }));
            }
            let auto_badges = load_settings()
                .get("autoBadges")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let running = STATUS
                .lock()
                .unwrap()
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let queue_empty = load_settings()
                .get("games")
                .and_then(Value::as_array)
                .map(|items| items.is_empty())
                .unwrap_or(true);
            // не вытесняем идущий просмотр ради баллов: один стрим за раз
            let streak_watching = !STREAK_ACTIVE.lock().unwrap().is_null();
            if auto_badges && !running && queue_empty && !streak_watching {
                if let Some((slug, name)) = first_badge_target() {
                    push_log("info", format!("Беру бесплатный бейдж: {name}"));
                    let _ = start_miner(Some(app.clone()), &slug);
                }
            }
            let _ = app.emit("state", snapshot_from_profile());
        }
    });
}

fn update_tray_tooltip(app: &tauri::AppHandle) {
    let Some(holder) = app.try_state::<TrayHolder>() else { return };
    let guard = holder.0.lock().unwrap();
    let Some(tray) = guard.as_ref() else { return };
    let status = STATUS.lock().unwrap().clone();
    let running = status.get("running").and_then(Value::as_bool).unwrap_or(false);
    let game = text_of(status.get("game"));
    let channel = text_of(status.get("channel").and_then(|value| value.get("login")));
    let minutes = read_json(progress_path())
        .and_then(|progress| progress.get("watch").and_then(|watch| watch.get("currentMinutes")).and_then(Value::as_f64))
        .unwrap_or(0.0);
    let idle_seconds = LAST_TICK
        .lock()
        .unwrap()
        .map(|at| at.elapsed().as_secs())
        .unwrap_or(0);
    let text = if running {
        format!(
            "DropForge — фарм идёт: {} / {} · {} мин · проверка {} с назад",
            if channel.is_empty() { "канал" } else { &channel },
            if game.is_empty() { "игра" } else { &game },
            minutes.round(),
            idle_seconds
        )
    } else {
        format!("DropForge — простой · последняя проверка {} с назад", idle_seconds)
    };
    let short: String = text.chars().take(120).collect();
    let _ = tray.set_tooltip(Some(short.as_str()));
}

fn start_tray_updater(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        update_tray_tooltip(&app);
        std::thread::sleep(std::time::Duration::from_secs(15));
    });
}


/* ------------------------------------------------------- watch streak keeper */

fn streak_path() -> PathBuf {
    profile_dir().join("streaks.json")
}

fn load_streaks() -> Value {
    read_json(streak_path()).unwrap_or_else(|| json!({ "channels": [] }))
}

fn save_streaks(value: &Value) {
    let text = match serde_json::to_string_pretty(value) {
        Ok(text) => text,
        Err(error) => {
            log_warn(format!("Стрик: не удалось сериализовать streaks.json: {error}"));
            return;
        }
    };
    if let Err(error) = write_atomic(streak_path(), text) {
        log_warn(format!("Стрик: не удалось сохранить streaks.json: {error}"));
    }
}

fn streak_cfg() -> Value {
    load_settings()
        .get("streakKeeper")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn streak_flag(key: &str, default: bool) -> bool {
    streak_cfg().get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn streak_number(key: &str, default: u64) -> u64 {
    streak_cfg().get(key).and_then(Value::as_u64).unwrap_or(default)
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn system_language() -> String {
    let code = reg_value(
        "SYSTEM\\CurrentControlSet\\Control\\Nls\\Language",
        "InstallLanguage",
    )
    .unwrap_or_default();
    if code == "0419" { "ru".to_string() } else { "en".to_string() }
}

fn effective_language(settings: &Value) -> String {
    match text_of(settings.get("language")).as_str() {
        "ru" => "ru".to_string(),
        "en" => "en".to_string(),
        _ => system_language(),
    }
}

fn pseudo_random(max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos % max
}

fn number_f(value: Option<&Value>, default: f64) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(default),
        _ => default,
    }
}

fn streak_seconds_bounds() -> (u64, u64) {
    let cfg = streak_cfg();
    let min = number_f(cfg.get("minMinutes"), 9.2).max(1.0);
    let max = number_f(cfg.get("maxMinutes"), 20.0).max(min);
    (((min * 60.0).round() as u64).max(60), ((max * 60.0).round() as u64).max(60))
}

fn next_duration_seconds() -> u64 {
    let (min, max) = streak_seconds_bounds();
    if max <= min {
        return min;
    }
    let range = max - min + 1;
    let mut candidate = min + pseudo_random(range);
    let last = *LAST_DURATION_SECS.lock().unwrap();
    if last > 0 && candidate.abs_diff(last) < 45 {
        candidate = min + (candidate - min + 137) % range;
    }
    *LAST_DURATION_SECS.lock().unwrap() = candidate;
    candidate
}

fn streak_reset_day(data: &mut Value) {
    let date = today();
    let changed = data.get("date").and_then(Value::as_str) != Some(date.as_str());
    if !changed {
        return;
    }
    data["date"] = json!(date);
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            item["watchedToday"] = json!(false);
        }
    }
}

static LOCAL_DROPS_RESTORED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Восстанавливает последние локальные кампании из журнала: PubSub-событие
/// могло прийти до перезапуска приложения, и тогда ящик у канала терялся.
fn restore_local_drops_from_logs() {
    if LOCAL_DROPS_RESTORED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    streak_resolve_local_drops();
    let Ok(text) = std::fs::read_to_string(log_file_path()) else {
        return;
    };
    let mut seen = std::collections::HashSet::new();
    for line in text.lines().rev() {
        let Some(index) = line.find("[drop-progress]:") else {
            continue;
        };
        let raw = line[index + "[drop-progress]:".len()..].trim();
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let data = value.get("data").cloned().unwrap_or(Value::Null);
        if data.get("is_sitewide").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let channel_id = text_of(data.get("channel_id"));
        if channel_id.is_empty() || !seen.insert(channel_id.clone()) {
            continue;
        }
        streak_mark_local_drop(
            &channel_id,
            &text_of(data.get("drop_id")),
            data.get("current_progress_min").and_then(Value::as_f64).unwrap_or(0.0),
            data.get("required_progress_min").and_then(Value::as_f64).unwrap_or(0.0),
        );
    }
}

fn streak_view() -> Value {
    restore_local_drops_from_logs();
    let cfg = streak_cfg();
    let mut data = load_streaks();
    streak_reset_day(&mut data);
    let mut sessions = data.get("sessions").and_then(Value::as_array).cloned().unwrap_or_default();
    sessions.reverse();
    sessions.truncate(20);
    json!({
        "enabled": cfg.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        "dailyLimit": cfg.get("dailyLimit").and_then(Value::as_u64).unwrap_or(5),
        "minMinutes": number_f(cfg.get("minMinutes"), 9.2),
        "maxMinutes": number_f(cfg.get("maxMinutes"), 20.0),
        "delayMaxMinutes": cfg.get("delayMaxMinutes").and_then(Value::as_u64).unwrap_or(7),
        "claimChests": cfg.get("claimChests").and_then(Value::as_bool).unwrap_or(true),
        "active": STREAK_ACTIVE.lock().unwrap().clone(),
        "pendingAt": *STREAK_PENDING_AT.lock().unwrap(),
        "channels": data.get("channels").cloned().unwrap_or(json!([])),
        "sessions": json!(sessions),
    })
}

fn streak_gql(query: &str, variables: Value, token: &str) -> Option<Value> {
    streak_gql_body(&json!({ "query": query, "variables": variables }), token)
}

/// Тот же запрос, но с готовым телом: нужно для persisted-запросов
/// (operationName + extensions.persistedQuery), которые Twitch отдаёт только так.
fn streak_gql_body(body: &Value, token: &str) -> Option<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let request = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", &auth_client_id())
        .header("Authorization", &format!("OAuth {token}"))
        .header("Content-Type", "application/json")
        .send(body.to_string());
    let mut response = match request {
        Ok(response) => response,
        Err(_) => return None,
    };
    match response.body_mut().read_json::<Value>() {
        Ok(value) => Some(value),
        Err(_) => None,
    }
}

fn fetch_watch_streaks(token: &str, logins: &[String]) -> std::collections::HashMap<String, u64> {
    let mut result = std::collections::HashMap::new();
    for chunk in logins.chunks(12) {
        let mut parts = Vec::new();
        for (index, login) in chunk.iter().enumerate() {
            parts.push(format!(
                "c{index}: channel(name:\"{login}\") {{ self {{ viewerMilestones {{ value category }} }} }}"
            ));
        }
        let query = format!("query {{ {} }}", parts.join(" "));
        let Some(response) = streak_gql(&query, json!({}), token) else { continue };
        let Some(data) = response.get("data") else { continue };
        for (index, login) in chunk.iter().enumerate() {
            let key = format!("c{index}");
            let value = data
                .get(&key)
                .and_then(|channel| channel.get("self"))
                .and_then(|me| me.get("viewerMilestones"))
                .and_then(Value::as_array)
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| text_of(item.get("category")) == "WATCH_STREAK")
                })
                .and_then(|item| text_of(item.get("value")).parse::<u64>().ok());
            if let Some(value) = value {
                result.insert(login.clone(), value);
            }
        }
    }
    result
}

fn refresh_streak_live() {
    let _guard = STREAK_DATA.lock().unwrap();
    let token = match load_token() {
        Some(token) => token,
        None => return,
    };
    let mut data = load_streaks();
    let logins: Vec<String> = data
        .get("channels")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(item.get("login"))).filter(|login| !login.is_empty()).collect())
        .unwrap_or_default();
    if logins.is_empty() {
        return;
    }
    let mut live_map: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut broadcast_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for chunk in logins.chunks(50) {
        let response = streak_gql(
            "query($logins:[String!]!){ users(logins:$logins){ login stream { id } } }",
            json!({ "logins": chunk }),
            &token,
        );
        let Some(response) = response else { continue };
        if let Some(items) = response
            .get("data")
            .and_then(|data| data.get("users"))
            .and_then(Value::as_array)
        {
            for item in items {
                let login = text_of(item.get("login"));
                let live = item.get("stream").map(|stream| !stream.is_null()).unwrap_or(false);
                if !login.is_empty() {
                    let broadcast = item
                        .get("stream")
                        .and_then(|stream| stream.get("id"))
                        .map(|value| text_of(Some(value)))
                        .unwrap_or_default();
                    if !broadcast.is_empty() {
                        broadcast_map.insert(login.clone(), broadcast);
                    }
                    live_map.insert(login, live);
                }
            }
        }
    }
    let streak_map = fetch_watch_streaks(&token, &logins);
    log_info(format!("Стрик: проверка эфиров — каналов {}, в эфире {}, серии у {}", logins.len(), live_map.values().filter(|value| **value).count(), streak_map.len()));
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            let login = text_of(item.get("login"));
            if let Some(live) = live_map.get(&login) {
                item["live"] = json!(*live);
            }
            if let Some(streak) = streak_map.get(&login) {
                let previous = item.get("streak").and_then(Value::as_u64);
                item["streak"] = json!(*streak);
                if previous != Some(*streak) {
                    item["streakChangedAt"] = json!(chrono::Utc::now().to_rfc3339());
                    if previous.map(|value| *streak > value).unwrap_or(false) {
                        item["streakGainedAt"] = json!(chrono::Utc::now().to_rfc3339());
                    }
                }
            }
            if let Some(broadcast) = broadcast_map.get(&login) {
                item["broadcastId"] = json!(*broadcast);
            }
        }
    }
    data["liveCheckedAt"] = json!(chrono::Utc::now().to_rfc3339());
    save_streaks(&data);
    drop(_guard);
    // баллы канала: проверяем понемногу за тик, чтобы не задерживать обновление эфиров
    refresh_streak_points(3);
}

fn refresh_follows() -> Result<usize, String> {
    let token = load_token().ok_or("нет входа")?;
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(25)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let response: Value = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", &auth_client_id())
        .header("Authorization", &format!("OAuth {token}"))
        .header("Content-Type", "application/json")
        .send(json!({
            "operationName": "ChannelFollows",
            "variables": { "limit": 100, "order": "ASC" },
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": "eecf815273d3d949e5cf0085cc5084cd8a1b5b7b6f7990cf43cb0beadf546907"
                }
            }
        }).to_string())
        .ok()
        .and_then(|response| response.into_body().read_json::<Value>().ok())
        .ok_or("нет ответа от Twitch")?;
    let edges = response
        .get("data")
        .and_then(|data| data.get("user"))
        .and_then(|user| user.get("follows"))
        .and_then(|follows| follows.get("edges"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if edges.is_empty() {
        return Err("не удалось получить подписки: нужен повторный вход со скоупом user:read:follows".into());
    }
    // чтение-правка-запись streaks.json — под STREAK_DATA, сеть уже позади; иначе параллельное
    // закрытие сессии или отметка эфира терялись перезаписью. Снимаем до refresh_streak_live,
    // который берёт ту же блокировку сам.
    let streak_guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    let existing: Vec<Value> = data
        .get("channels")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut channels: Vec<Value> = Vec::new();
    for edge in edges {
        let Some(node) = edge.get("node") else { continue };
        let login = text_of(node.get("login"));
        let id = text_of(node.get("id"));
        if login.is_empty() || id.is_empty() {
            continue;
        }
        let previous = existing
            .iter()
            .find(|item| text_of(item.get("login")) == login)
            .cloned()
            .unwrap_or(Value::Null);
        channels.push(json!({
            "login": login,
            "id": id,
            "avatar": text_of(node.get("profileImageURL")),
            "live": previous.get("live").and_then(Value::as_bool).unwrap_or(false),
            "watchedToday": previous.get("watchedToday").and_then(Value::as_bool).unwrap_or(false),
            "lastWatchedAt": previous.get("lastWatchedAt").cloned().unwrap_or(Value::Null),
            "pointsEnabled": previous.get("pointsEnabled").cloned().unwrap_or(Value::Null),
            "pointsCheckedAt": previous.get("pointsCheckedAt").cloned().unwrap_or(Value::Null),
            "localDrop": previous.get("localDrop").cloned().unwrap_or(Value::Null),
            // история баланса переживает обновление подписок
            "balance": previous.get("balance").cloned().unwrap_or(Value::Null),
            "balanceAt": previous.get("balanceAt").cloned().unwrap_or(Value::Null),
        }));
    }
    streak_reset_day(&mut data);
    data["channels"] = json!(channels);
    data["updatedAt"] = json!(chrono::Utc::now().to_rfc3339());
    save_streaks(&data);
    drop(streak_guard);
    // новый список подписок: сразу дозаполняем флаг баллов у тех, кого ещё не проверяли
    refresh_streak_points(25);
    log_info(format!("Стрик: подписки загружены ({})", channels_len(&data)));
    refresh_streak_live();
    Ok(channels_len(&data))
}

fn channels_len(data: &Value) -> usize {
    data.get("channels").and_then(Value::as_array).map(|items| items.len()).unwrap_or(0)
}

fn streak_topics() -> String {
    load_streaks()
        .get("channels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(80)
                .map(|item| text_of(item.get("id")))
                .filter(|id| !id.is_empty())
                .map(|id| format!("video-playback-by-id.{id}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

fn streak_mark_live(channel_id: &str, live: bool) {
    let _guard = STREAK_DATA.lock().unwrap();
    if channel_id.is_empty() {
        return;
    }
    let mut data = load_streaks();
    streak_reset_day(&mut data);
    let mut changed = false;
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            if text_of(item.get("id")) == channel_id {
                item["live"] = json!(live);
                if live {
                    item["lastLiveAt"] = json!(chrono::Utc::now().to_rfc3339());
                }
                changed = true;
            }
        }
    }
    if changed {
        save_streaks(&data);
    }
}

/// Сбрасывает набор глобальных дропов: после обновления инвентаря он устарел.
fn reset_global_drops() {
    *GLOBAL_DROPS.lock().unwrap() = None;
}

static LAST_FORCED_PROGRESS: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Обновляет инвентарь вне очереди — чтобы понять, глобальный это дроп или нет.
/// Не чаще раза в две минуты, сеть идёт в отдельном потоке.
fn force_progress_refresh() {
    {
        let mut guard = LAST_FORCED_PROGRESS.lock().unwrap();
        if let Some(at) = *guard {
            if at.elapsed() < std::time::Duration::from_secs(120) {
                return;
            }
        }
        *guard = Some(std::time::Instant::now());
    }
    std::thread::spawn(|| {
        let _ = refresh_progress();
        reset_global_drops();
        streak_resolve_local_drops();
    });
}

/// Все id дропов, которые встречаются в глобальных кампаниях: прогресс из
/// инвентаря плюс кэш каталога. Набор пересобирается раз в 10 минут.
fn collect_global_drop_ids() -> std::collections::HashSet<String> {
    // Дропы кампаний с ограничением по каналам (allow.channels) — не глобальные:
    // их видно только на этих каналах, значит у стрика должен быть значок.
    let mut restricted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut catalog_ids: Vec<String> = Vec::new();
    if let Some(cache) = read_json(profile_dir().join("catalog-cache.json")) {
        if let Some(campaigns) = cache.get("campaigns").and_then(Value::as_array) {
            for campaign in campaigns {
                let channel_bound = campaign
                    .get("allow")
                    .and_then(|allow| allow.get("channels"))
                    .and_then(Value::as_array)
                    .map(|channels| !channels.is_empty())
                    .unwrap_or(false)
                    || campaign.get("local").and_then(Value::as_bool).unwrap_or(false);
                for drop in campaign
                    .get("timeBasedDrops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    let id = text_of(drop.get("id"));
                    if id.is_empty() {
                        continue;
                    }
                    if channel_bound {
                        restricted.insert(id);
                    } else {
                        catalog_ids.push(id);
                    }
                }
            }
        }
    }
    let mut set = std::collections::HashSet::new();
    if let Some(progress) = read_json(progress_path()) {
        if let Some(drops) = progress.get("drops").and_then(Value::as_object) {
            for id in drops.keys() {
                if !restricted.contains(id) {
                    set.insert(id.clone());
                }
            }
        }
    }
    for id in catalog_ids {
        if !restricted.contains(&id) {
            set.insert(id);
        }
    }
    set
}

/// Дроп принадлежит глобальной кампании? `is_sitewide` тут не помощник: у
/// кампаний с ограничением по каналам он тоже false.
fn known_global_drop(drop_id: &str) -> bool {
    if drop_id.is_empty() {
        return false;
    }
    let mut guard = GLOBAL_DROPS.lock().unwrap();
    let stale = guard
        .as_ref()
        .map(|(at, _)| at.elapsed() > std::time::Duration::from_secs(600))
        .unwrap_or(true);
    if stale {
        *guard = Some((std::time::Instant::now(), collect_global_drop_ids()));
    }
    guard
        .as_ref()
        .map(|(_, set)| set.contains(drop_id))
        .unwrap_or(false)
}

/// Выкидывает ложные локальные кампании, которые могли записаться раньше.
/// Разрешает кандидатов в локальные кампании: дроп сначала попадает в
/// localDropPending и становится значком только если и после обновления
/// инвентаря не оказался дропом глобальной кампании.
fn streak_resolve_local_drops() {
    let mut events: Vec<String> = Vec::new();
    {
        let _guard = STREAK_DATA.lock().unwrap();
        let mut data = load_streaks();
        let mut changed = false;
        if let Some(items) = data["channels"].as_array_mut() {
            for item in items {
                let login = text_of(item.get("login"));
                // подтверждённая запись могла оказаться глобальным дропом
                let confirmed = item.get("localDrop").cloned().unwrap_or(Value::Null);
                if !confirmed.is_null() && known_global_drop(&text_of(confirmed.get("dropId"))) {
                    item["localDrop"] = Value::Null;
                    changed = true;
                    events.push(format!("{login} — это глобальный дроп, значок убран"));
                }
                let pending = item.get("localDropPending").cloned().unwrap_or(Value::Null);
                if pending.is_null() {
                    continue;
                }
                if known_global_drop(&text_of(pending.get("dropId"))) {
                    item["localDropPending"] = Value::Null;
                    changed = true;
                    continue;
                }
                let at = chrono::DateTime::parse_from_rfc3339(&text_of(pending.get("at")))
                    .map(|value| value.timestamp())
                    .unwrap_or(0);
                if chrono::Utc::now().timestamp() - at >= 90 {
                    events.push(format!(
                        "{login} — локальная кампания {}/{} мин",
                        pending.get("current").and_then(Value::as_f64).unwrap_or(0.0),
                        pending.get("required").and_then(Value::as_f64).unwrap_or(0.0)
                    ));
                    item["localDrop"] = pending;
                    item["localDropPending"] = Value::Null;
                    changed = true;
                }
            }
        }
        if changed {
            save_streaks(&data);
        }
    }
    for event in events {
        log_info(format!("Стрик: {event}"));
    }
}

/// Кандидат в локальную кампанию: PubSub присылает drop-progress только для
/// не-sitewide дропов, но так же выглядят и глобальные кампании с allowlist,
/// поэтому значок ставим не сразу, а после сверки с инвентарём.
fn streak_mark_local_drop(channel_id: &str, drop_id: &str, current: f64, required: f64) {
    if channel_id.is_empty() || drop_id.is_empty() {
        return;
    }
    if known_global_drop(drop_id) {
        return;
    }
    // инвентарь мог ещё не знать про этот дроп — обновляем прогресс
    force_progress_refresh();
    let _guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    let mut changed = false;
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            if text_of(item.get("id")) == channel_id {
                // время первого появления сохраняем, иначе отсчёт 90 с не истечёт
                let previous = item.get("localDropPending").cloned().unwrap_or(Value::Null);
                let at = if text_of(previous.get("dropId")) == drop_id {
                    text_of(previous.get("at"))
                } else {
                    String::new()
                };
                let at = if at.is_empty() {
                    chrono::Utc::now().to_rfc3339()
                } else {
                    at
                };
                item["localDropPending"] = json!({
                    "dropId": drop_id,
                    "current": current,
                    "required": required,
                    "at": at,
                });
                changed = true;
            }
        }
    }
    if changed {
        save_streaks(&data);
    }
}
/// Возвращает (логин, баллы до) — сетевую часть делает вызывающий.
fn stop_streak_fast() -> Option<(String, Option<u64>)> {
    {
        let mut gen = STREAK_GEN.lock().unwrap();
        *gen += 1;
    }
    let active = STREAK_ACTIVE.lock().unwrap().clone();
    if let Some(mut child) = STREAK_CHILD.lock().unwrap().take() {
        let _ = child.kill();
    }
    *STREAK_ACTIVE.lock().unwrap() = Value::Null;
    *STREAK_PENDING_AT.lock().unwrap() = 0;
    let login = text_of(active.get("login"));
    if login.is_empty() {
        None
    } else {
        Some((login, active.get("pointsBefore").and_then(Value::as_u64)))
    }
}

fn stop_streak() {
    if let Some((login, points_before)) = stop_streak_fast() {
        finish_streak_session(&login, points_before, None);
    }
}

fn channel_points(token: &str, login: &str) -> Option<u64> {
    let response = streak_gql(
        "query($login:String!){ channel(name:$login){ self { communityPoints { balance } } } }",
        json!({ "login": login }),
        token,
    )?;
    response
        .get("data")
        .and_then(|data| data.get("channel"))
        .and_then(|channel| channel.get("self"))
        .and_then(|me| me.get("communityPoints"))
        .and_then(|points| points.get("balance"))
        .and_then(Value::as_u64)
}

/// Баланс перед стартом важен для дельты: один таймаут GQL не должен оставлять
/// сессию без «баллов до» и превращать нормальный просмотр в «0 баллов».
fn channel_points_retry(token: &str, login: &str) -> Option<u64> {
    for attempt in 0..3 {
        if let Some(value) = channel_points(token, login) {
            return Some(value);
        }
        std::thread::sleep(std::time::Duration::from_millis(300 * (attempt + 1)));
    }
    None
}

/// Последний известный баланс канала из streaks.json — запасной вариант, если
/// Twitch не ответил перед стартом.
fn streak_channel_balance(login: &str) -> Option<u64> {
    load_streaks()
        .get("channels")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find(|item| text_of(item.get("login")) == login))
        .and_then(|item| item.get("balance"))
        .and_then(Value::as_u64)
}

/// История баланса канала: сохраняем в streaks.json, чтобы мини-окно офлайн-канала
/// брало баллы локально и не ходило в Twitch при каждом открытии.
fn streak_save_balance(login: &str, balance: u64) {
    if login.is_empty() {
        return;
    }
    let _guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    let mut changed = false;
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            if text_of(item.get("login")) == login {
                item["balance"] = json!(balance);
                item["balanceAt"] = json!(chrono::Utc::now().to_rfc3339());
                changed = true;
            }
        }
    }
    if changed {
        save_streaks(&data);
    }
}

/// Баланс офлайн-канала обновляем раз в сутки: строго в момент старта стрима
/// (PubSub stream-up) или суточным догоном, если стрим мы не поймали.
const STREAK_BALANCE_TTL: i64 = 24 * 60 * 60;

fn streak_balance_stale(login: &str) -> bool {
    let data = load_streaks();
    let Some(item) = data
        .get("channels")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find(|item| text_of(item.get("login")) == login))
    else {
        return false;
    };
    if item.get("balance").map(Value::is_null).unwrap_or(true) {
        return true;
    }
    match chrono::DateTime::parse_from_rfc3339(&text_of(item.get("balanceAt"))) {
        Ok(at) => chrono::Utc::now().timestamp() - at.timestamp() >= STREAK_BALANCE_TTL,
        Err(_) => true,
    }
}

/// Тянет баланс с Twitch и кладёт в историю. Возвращает актуальное значение.
fn streak_refresh_balance(login: &str) -> Option<u64> {
    if login.is_empty() {
        return None;
    }
    // у канала без программы баллов истории не будет — не пишем туда нули
    if streak_channel_points(login) == Some(false) {
        return None;
    }
    let token = load_token()?;
    let balance = channel_points_retry(&token, login)?;
    streak_save_balance(login, balance);
    log_info(format!("Стрик: баланс {login} обновлён — {balance}"));
    Some(balance)
}

/// Суточный догон: обновляет историю баланса у каналов, где она протухла.
/// По одному каналу за проход, чтобы не долбить Twitch пачкой.
fn streak_touch_balances(limit: usize) {
    let stale: Vec<String> = load_streaks()
        .get("channels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| text_of(item.get("login")))
                .filter(|login| !login.is_empty() && streak_balance_stale(login))
                .take(limit)
                .collect()
        })
        .unwrap_or_default();
    for login in stale {
        streak_refresh_balance(&login);
    }
}

/// Как часто перепроверять, есть ли у канала баллы: неделя.
const STREAK_POINTS_TTL: i64 = 7 * 24 * 60 * 60;
/// sha256 persisted-запроса ChannelPointsContext (тот же, что у веб-клиента Twitch).
const CHANNEL_POINTS_HASH: &str = "1530a003a7d374b0380b79db0be0534f30ff46e61cffa2bc0e2468a909fbc024";

/// Включена ли у канала программа баллов (channel points). Баллы бывают только у
/// аффилиатов и партнёров: у начинающих каналов их нет, а вместе с ними нет и
/// watch-серии — смотреть такой канал ради серии бессмысленно.
fn channel_points_enabled(token: &str, login: &str) -> Option<bool> {
    let body = json!({
        "operationName": "ChannelPointsContext",
        "variables": { "channelLogin": login },
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": CHANNEL_POINTS_HASH } },
    });
    if let Some(response) = streak_gql_body(&body, token) {
        if let Some(enabled) = response
            .get("data")
            .and_then(|data| data.get("community"))
            .and_then(|community| community.get("channel"))
            .and_then(|channel| channel.get("communityPointsSettings"))
            .and_then(|settings| settings.get("isEnabled"))
            .and_then(Value::as_bool)
        {
            return Some(enabled);
        }
    }
    // резерв, если persisted-запрос не отдался: баллы доступны только аффилиатам/партнёрам
    let response = streak_gql(
        "query($login:String!){ user(login:$login){ roles { isAffiliate isPartner } } }",
        json!({ "login": login }),
        token,
    )?;
    let roles = response.get("data")?.get("user")?.get("roles")?;
    let affiliate = roles.get("isAffiliate").and_then(Value::as_bool).unwrap_or(false);
    let partner = roles.get("isPartner").and_then(Value::as_bool).unwrap_or(false);
    Some(affiliate || partner)
}

fn streak_points_stale(item: &Value) -> bool {
    if item.get("pointsEnabled").map(Value::is_null).unwrap_or(true) {
        return true;
    }
    let checked = text_of(item.get("pointsCheckedAt"));
    match chrono::DateTime::parse_from_rfc3339(&checked) {
        Ok(at) => chrono::Utc::now().timestamp() - at.timestamp() >= STREAK_POINTS_TTL,
        Err(_) => true,
    }
}

/// Обновляет флаг «есть баллы канала» у каналов, где он протух (неделя) или не
/// проверялся ни разу. limit — сколько каналов за проход: запросы последовательные.
fn refresh_streak_points(limit: usize) {
    let Some(token) = load_token() else { return };
    let logins: Vec<String> = {
        let _guard = STREAK_DATA.lock().unwrap();
        let data = load_streaks();
        data.get("channels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| streak_points_stale(item))
                    .map(|item| text_of(item.get("login")))
                    .filter(|login| !login.is_empty())
                    .take(limit)
                    .collect()
            })
            .unwrap_or_default()
    };
    if logins.is_empty() {
        return;
    }
    let mut updates: Vec<(String, bool)> = Vec::new();
    for login in &logins {
        if let Some(enabled) = channel_points_enabled(&token, login) {
            log_info(format!(
                "Стрик: баллы канала {login} — {}",
                if enabled { "есть" } else { "нет, фарм недоступен" }
            ));
            updates.push((login.clone(), enabled));
        }
    }
    if updates.is_empty() {
        return;
    }
    let _guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    let now = chrono::Utc::now().to_rfc3339();
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            let login = text_of(item.get("login"));
            if let Some((_, enabled)) = updates.iter().find(|(name, _)| name == &login) {
                item["pointsEnabled"] = json!(*enabled);
                item["pointsCheckedAt"] = json!(now);
            }
        }
    }
    save_streaks(&data);
}

/// Закэшированный флаг баллов канала: None — ещё не проверяли.
fn streak_channel_points(login: &str) -> Option<bool> {
    load_streaks()
        .get("channels")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find(|item| text_of(item.get("login")) == login))
        .and_then(|item| item.get("pointsEnabled"))
        .and_then(Value::as_bool)
}

// вызывать под STREAK_DATA: startedAt последней открытой (без endedAt) сессии канала
fn streak_open_session_started(login: &str) -> Option<String> {
    load_streaks()
        .get("sessions")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().rev().find(|session| {
            text_of(session.get("login")) == login
                && session.get("endedAt").map(Value::is_null).unwrap_or(false)
        }))
        .map(|session| text_of(session.get("startedAt")))
}

fn finish_streak_session(login: &str, points_before: Option<u64>, app: Option<tauri::AppHandle>) {
    // уже закрыта другим потоком — ничего не делаем и не пишем дубль в журнал;
    // проверка под блокировкой (файл пишется не атомарно), startedAt — чтобы после сети
    // не закрыть новую сессию того же канала вместо этой
    let started_at = {
        let _guard = STREAK_DATA.lock().unwrap();
        streak_open_session_started(login)
    };
    let Some(started_at) = started_at else {
        return;
    };
    // сетевые запросы (до 2×20 с + пауза) идут БЕЗ блокировки STREAK_DATA, иначе на это
    // время встают события PubSub (stream-up/down), планировщик и обновление списка
    let token = load_token().unwrap_or_default();
    let mut points_after = channel_points(&token, login);
    if points_after.is_none() && !token.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(700));
        points_after = channel_points(&token, login);
    }
    let _guard = STREAK_DATA.lock().unwrap();
    // за время запросов сессию мог закрыть другой поток (таймер и вотчер сходятся здесь),
    // а для того же канала — открыться новая; закрываем только ту же самую сессию
    if streak_open_session_started(login).as_deref() != Some(started_at.as_str()) {
        return;
    }
    let delta = match (points_before, points_after) {
        (Some(before), Some(after)) if after > before => Some(after - before),
        _ => None,
    };
    let mut data = load_streaks();
    streak_reset_day(&mut data);
    log_info(format!(
        "Стрик: финиш {login}, баллы {:?} → {:?}, дельта {:?}",
        points_before, points_after, delta
    ));
    let mut gained = false;
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            if text_of(item.get("login")) != login {
                continue;
            }
            item["watchedToday"] = json!(true);
            item["lastWatchedAt"] = json!(chrono::Utc::now().to_rfc3339());
            let broadcast = text_of(item.get("broadcastId"));
            if !broadcast.is_empty() {
                item["lastWatchedBroadcast"] = json!(broadcast);
            }
            if delta.map(|value| value > 449).unwrap_or(false) {
                item["streakGainedAt"] = json!(chrono::Utc::now().to_rfc3339());
                item["streakGainedPoints"] = json!(delta.unwrap_or(0));
                gained = true;
            }
            if let Some(value) = delta {
                item["pointsDelta"] = json!(value);
            }
            if let Some(value) = points_after {
                item["balance"] = json!(value);
                item["balanceAt"] = json!(chrono::Utc::now().to_rfc3339());
            }
        }
    }
    save_streaks(&data);
    finish_session_record(login, points_after, delta.map(|value| value > 449).unwrap_or(false));
    push_log(
        "info",
        format!(
            "Стрик: просмотр {login} завершён{}",
            match delta {
                Some(value) if gained => format!(" · серия продлена, +{value} баллов"),
                Some(value) => format!(" · +{value} баллов"),
                None => String::new(),
            }
        ),
    );
    if let Some(handle) = app {
        let _ = handle.emit("state", snapshot_from_profile());
    }
}

fn close_open_sessions(login: Option<&str>, points_after: Option<u64>) {
    let mut data = load_streaks();
    let ended_at = chrono::Utc::now().to_rfc3339();
    let mut changed = false;
    if let Some(sessions) = data["sessions"].as_array_mut() {
        for session in sessions.iter_mut() {
            if !session.get("endedAt").map(Value::is_null).unwrap_or(true) {
                continue;
            }
            if let Some(target) = login {
                if text_of(session.get("login")) != target {
                    continue;
                }
            }
            session["endedAt"] = json!(ended_at);
            session["pointsAfter"] = match points_after {
                Some(value) => json!(value),
                None => Value::Null,
            };
            changed = true;
        }
    }
    if changed {
        save_streaks(&data);
    }
}

/// Дозаполняет `pointsAfter` у сессий, закрытых не по-человечески: при запуске
/// после обновления, падения или зависания. Сначала берём баланс из следующей
/// сессии того же канала (он и есть «сколько стало»), а для последней сессии
/// спрашиваем Twitch один раз. Так в истории вместо прочерка появляется прирост.
fn backfill_session_points(app: Option<tauri::AppHandle>) {
    let Some(token) = load_token() else { return };
    struct Planned {
        login: String,
        started_at: String,
        points: Option<u64>,
    }
    let mut planned: Vec<Planned> = Vec::new();
    let mut fetch_logins: Vec<String> = Vec::new();
    // Первый проход только читает файл: сетевые запросы нельзя делать под STREAK_DATA,
    // иначе на время ответа Twitch встают PubSub, таймеры и закрытие сессий.
    {
        let _guard = STREAK_DATA.lock().unwrap();
        let data = load_streaks();
        let sessions = data
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (index, session) in sessions.iter().enumerate() {
            let ended = session
                .get("endedAt")
                .map(|value| !value.is_null())
                .unwrap_or(false);
            let missing = session
                .get("pointsAfter")
                .map(Value::is_null)
                .unwrap_or(true);
            if !ended || !missing {
                continue;
            }
            let login = text_of(session.get("login"));
            if login.is_empty() {
                continue;
            }
            let next = sessions[index + 1..]
                .iter()
                .find(|next| text_of(next.get("login")) == login)
                .and_then(|next| next.get("pointsBefore").and_then(Value::as_u64));
            if next.is_none() && !fetch_logins.iter().any(|name| name == &login) {
                fetch_logins.push(login.clone());
            }
            planned.push(Planned {
                login,
                started_at: text_of(session.get("startedAt")),
                points: next,
            });
        }
    }
    if planned.is_empty() {
        return;
    }
    let mut fetched: Vec<(String, u64)> = Vec::new();
    for login in fetch_logins.iter().take(5) {
        if let Some(value) = channel_points(&token, login) {
            fetched.push((login.clone(), value));
        }
    }
    let _guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    let mut sessions = data
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut changed = false;
    for target in planned {
        let points = match target.points {
            Some(value) => Some(value),
            None => fetched
                .iter()
                .find(|(login, _)| login == &target.login)
                .map(|(_, value)| *value),
        };
        let Some(value) = points else { continue };
        // сессию могли закрыть/дописать, пока шли запросы: ищем ту же самую по
        // логину и времени старта и заполняем только если она всё ещё без баланса
        let Some(session) = sessions.iter_mut().find(|session| {
            text_of(session.get("login")) == target.login
                && text_of(session.get("startedAt")) == target.started_at
                && session.get("endedAt").map(|ended| !ended.is_null()).unwrap_or(false)
                && session.get("pointsAfter").map(Value::is_null).unwrap_or(true)
        }) else {
            continue;
        };
        let before = session.get("pointsBefore").and_then(Value::as_u64);
        // баланс не может уменьшиться — нулевой/битый ответ не записываем
        if before.map(|before| value < before).unwrap_or(false) {
            continue;
        }
        session["pointsAfter"] = json!(value);
        changed = true;
        push_log(
            "info",
            format!("Стрик: дозаполнил баланс {} — {value}", target.login),
        );
    }
    if !changed {
        return;
    }
    data["sessions"] = json!(sessions);
    save_streaks(&data);
    if let Some(handle) = app {
        let _ = handle.emit("state", snapshot_from_profile());
    }
}

fn record_session_start(login: &str, started_at: &str, points_before: Option<u64>, seconds: u64, unlimited: bool) {
    let _guard = STREAK_DATA.lock().unwrap();
    close_open_sessions(Some(login), points_before);
    let mut data = load_streaks();
    let mut sessions = data
        .get("sessions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    sessions.push(json!({
        "login": login,
        "startedAt": started_at,
        "endedAt": Value::Null,
        "pointsBefore": points_before,
        "pointsAfter": Value::Null,
        "minutes": if unlimited { 0.0 } else { (seconds as f64 / 60.0 * 10.0).round() / 10.0 },
        "seconds": if unlimited { 0 } else { seconds },
        "unlimited": unlimited,
        "gained": false,
        "chestsClaimed": 0,
        "bonusPoints": 0,
    }));
    let len = sessions.len();
    if len > 100 {
        sessions.drain(0..len - 100);
    }
    data["sessions"] = json!(sessions);
    save_streaks(&data);
}

fn finish_session_record(login: &str, points_after: Option<u64>, gained: bool) {
    let mut data = load_streaks();
    let ended_at = chrono::Utc::now().to_rfc3339();
    if let Some(sessions) = data["sessions"].as_array_mut() {
        for session in sessions.iter_mut().rev() {
            if text_of(session.get("login")) == login && session.get("endedAt").map(Value::is_null).unwrap_or(true) {
                session["endedAt"] = json!(ended_at);
                session["pointsAfter"] = json!(points_after);
                session["gained"] = json!(gained);
                break;
            }
        }
    }
    save_streaks(&data);
}

fn chest_status(token: &str, login: &str) -> Option<(u64, Option<String>, f64)> {
    let response = streak_gql(
        "query($login:String!){ channel(name:$login){ self { communityPoints { balance availableClaim { id } activeMultipliers { factor } } } } }",
        json!({ "login": login }),
        token,
    )?;
    let points = response
        .get("data")
        .and_then(|data| data.get("channel"))
        .and_then(|channel| channel.get("self"))
        .and_then(|me| me.get("communityPoints"))?;
    let balance = points.get("balance").and_then(Value::as_u64).unwrap_or(0);
    let claim = points
        .get("availableClaim")
        .and_then(|claim| claim.get("id"))
        .map(|value| text_of(Some(value)))
        .filter(|value| !value.is_empty());
    let factor = points
        .get("activeMultipliers")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("factor"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Some((balance, claim, factor))
}

fn claim_chest(token: &str, channel_id: &str, claim_id: &str) -> Option<(u64, u64)> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let response: Value = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", &auth_client_id())
        .header("Authorization", &format!("OAuth {token}"))
        .header("Content-Type", "application/json")
        .send(json!({
            "operationName": "ClaimCommunityPoints",
            "variables": { "input": { "channelID": channel_id, "claimID": claim_id } },
            "extensions": {
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": "46aaeebe02c99afdf4fc97c7c0cba964124bf6b0af229395f1f6d1feed05b3d0"
                }
            }
        }).to_string())
        .ok()?
        .body_mut()
        .read_json()
        .ok()?;
    let claim = response.get("data")?.get("claimCommunityPoints")?;
    if !claim.get("error").map(Value::is_null).unwrap_or(true) {
        return None;
    }
    let earned = claim
        .get("claim")
        .and_then(|claim| claim.get("pointsEarnedTotal"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let balance = claim
        .get("currentPoints")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some((earned, balance))
}

fn record_chest(login: &str, earned: u64) {
    let _guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    if let Some(items) = data["channels"].as_array_mut() {
        for item in items {
            if text_of(item.get("login")) == login {
                let total = item.get("chestsClaimed").and_then(Value::as_u64).unwrap_or(0) + 1;
                let points = item.get("pointsFromChests").and_then(Value::as_u64).unwrap_or(0) + earned;
                item["chestsClaimed"] = json!(total);
                item["pointsFromChests"] = json!(points);
                item["lastChestAt"] = json!(chrono::Utc::now().to_rfc3339());
            }
        }
    }
    if let Some(sessions) = data["sessions"].as_array_mut() {
        for session in sessions.iter_mut().rev() {
            if text_of(session.get("login")) == login && session.get("endedAt").map(Value::is_null).unwrap_or(false) {
                let chests = session.get("chestsClaimed").and_then(Value::as_u64).unwrap_or(0) + 1;
                let bonus = session.get("bonusPoints").and_then(Value::as_u64).unwrap_or(0) + earned;
                session["chestsClaimed"] = json!(chests);
                session["bonusPoints"] = json!(bonus);
                break;
            }
        }
    }
    save_streaks(&data);
}

fn start_chest_claimer(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        // проверяем не по таймеру, а в случайные 4–7 минут (с секундами)
        let delay = 240 + pseudo_random(181);
        std::thread::sleep(std::time::Duration::from_secs(delay));
        if !streak_flag("claimChests", true) {
            continue;
        }
        let active = STREAK_ACTIVE.lock().unwrap().clone();
        let login = text_of(active.get("login"));
        let channel_id = text_of(active.get("channelId"));
        if login.is_empty() || channel_id.is_empty() {
            continue;
        }
        let token = match load_token() {
            Some(token) => token,
            None => continue,
        };
        let Some((balance, claim, factor)) = chest_status(&token, &login) else {
            log_warn(format!("Сундук: {login} — статус не получен"));
            continue;
        };
        log_info(format!("Сундук: {login} — баланс {balance}, награда {}", if claim.is_some() { "есть" } else { "нет" }));
        let Some(claim_id) = claim else { continue };
        if let Some((earned, _balance)) = claim_chest(&token, &channel_id, &claim_id) {
            record_chest(&login, earned);
            push_log(
                "info",
                format!(
                    "Стрик: сундук {login} +{earned} баллов{}",
                    if factor > 0.0 { format!(" (множитель ×{:.1})", 1.0 + factor) } else { String::new() }
                ),
            );
            let _ = app.emit("state", snapshot_from_profile());
        }
    });
}

fn start_streak_watch(app: Option<tauri::AppHandle>, login: &str, channel_id: &str, seconds: u64) -> Value {
    if streak_channel_points(login) == Some(false) {
        log_warn(format!("Стрик: {login} без баллов канала — фарм недоступен"));
        return json!({ "error": "у канала нет баллов канала — фарм недоступен" });
    }
    if !STREAK_ACTIVE.lock().unwrap().is_null() {
        log_warn(format!("Стрик: запуск {login} отклонён — просмотр уже идёт"));
        return json!({ "error": "просмотр уже идёт" });
    }
    let Some(exe) = watcher_exe() else {
        return json!({ "error": "watcher-svc не найден" });
    };
    let token = load_token().unwrap_or_default();
    if token.is_empty() {
        return json!({ "error": "нужен вход в Twitch" });
    }
    let user_id = text_of(auth_state().get("userId"));
    // Один стрим за раз: просмотр ради баллов вытесняет фарм дропов.
    let miner_running = STATUS
        .lock()
        .unwrap()
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if miner_running {
        log_info(format!(
            "Стрик: остановлен фарм дропов — начат просмотр {login}"
        ));
        stop_miner();
    }
    let points_before = channel_points_retry(&token, login).or_else(|| streak_channel_balance(login));
    if points_before.is_none() {
        log_warn(format!("Стрик: не удалось получить баланс до старта {login}"));
    }
    let generation = {
        let mut gen = STREAK_GEN.lock().unwrap();
        *gen += 1;
        *gen
    };
    let unlimited = seconds == 0;
    log_info(format!(
        "Стрик: старт {login} (id {channel_id}), {} c, безлимит={}, баллы до={:?}",
        seconds, unlimited, points_before
    ));
    record_session_start(login, &chrono::Utc::now().to_rfc3339(), points_before, seconds, unlimited);
    let watch_minutes = if unlimited { 10080 } else { (seconds + 59) / 60 };
    if let Some(mut child) = STREAK_CHILD.lock().unwrap().take() {
        let _ = child.kill();
    }
    let mut command = Command::new(&exe);
    command
        .args([
            "--channel", login,
            "--channel-id", channel_id,
            "--user", &user_id,
            "--minutes", &watch_minutes.to_string(),
            "--interval", "20",
            "--points-only",
            "--stdin-token",
            "--exit-on-stdin-close",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    hide_console(&mut command);
    let Ok(mut child) = command.spawn() else {
        return json!({ "error": "не удалось запустить просмотр" });
    };
    if let Some(stdin) = child.stdin.as_mut() {
        use std::io::Write;
        let _ = writeln!(stdin, "{token}");
    }
    let stdout = child.stdout.take();
    *STREAK_CHILD.lock().unwrap() = Some(child);

    let until = if unlimited {
        0
    } else {
        chrono::Utc::now().timestamp() + seconds as i64
    };
    let display_minutes = if unlimited { 0.0 } else { (seconds as f64 / 60.0 * 10.0).round() / 10.0 };
    *STREAK_ACTIVE.lock().unwrap() = json!({
        "login": login,
        "channelId": channel_id,
        "minutes": display_minutes,
        "seconds": if unlimited { 0 } else { seconds },
        "until": until,
        "unlimited": unlimited,
        "pointsBefore": points_before,
        "chestsClaimed": 0,
        "bonusPoints": 0,
    });
    push_log(
        "info",
        if unlimited {
            format!("Стрик: смотрю {login} без ограничения по времени")
        } else {
            format!("Стрик: смотрю {login} ~{display_minutes} мин")
        },
    );
    if let Some(handle) = &app {
        let _ = handle.emit("state", snapshot_from_profile());
    }

    if let Some(stdout) = stdout {
        let handle = app.clone();
        let login_for_thread = login.to_string();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
                match event.get("event").and_then(Value::as_str) {
                    Some("error") => log_warn(format!("Стрик watcher: {}", text_of(event.get("message")))),
                    Some("tick") => log_info(format!(
                        "Стрик watcher tick: сегментов {}, spade {}{}",
                        text_of(event.get("chunksOk")),
                        text_of(event.get("spadeStatus")),
                        match event.get("progress") {
                            Some(value) if !value.is_null() => format!(", прогресс {value}"),
                            _ => String::new(),
                        }
                    )),
                    _ => {}
                }
            }
            // вотчер завершился сам: стрим закончился или упал
            if *STREAK_GEN.lock().unwrap() != generation {
                return;
            }
            let active = STREAK_ACTIVE.lock().unwrap().clone();
            if text_of(active.get("login")) == login_for_thread && !active.is_null() {
                *STREAK_ACTIVE.lock().unwrap() = Value::Null;
                STREAK_CHILD.lock().unwrap().take();
                let points_before = active.get("pointsBefore").and_then(Value::as_u64);
                push_log("info", format!("Стрик: {login_for_thread} завершился, закрываю сессию"));
                finish_streak_session(&login_for_thread, points_before, handle);
            }
        });
    }

    if !unlimited {
        let handle = app.clone();
        let login_owned = login.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(seconds));
            if *STREAK_GEN.lock().unwrap() != generation {
                log_info("Стрик: таймер старой сессии проигнорирован");
                return;
            }
            if let Some(mut child) = STREAK_CHILD.lock().unwrap().take() {
                let _ = child.kill();
            }
            *STREAK_ACTIVE.lock().unwrap() = Value::Null;
            finish_streak_session(&login_owned, points_before, handle);
        });
    }

    json!({ "ok": true, "login": login, "minutes": display_minutes, "seconds": seconds, "unlimited": unlimited })
}

fn streak_candidates() -> Vec<Value> {
    let _guard = STREAK_DATA.lock().unwrap();
    let mut data = load_streaks();
    streak_reset_day(&mut data);
    save_streaks(&data);
    data.get("channels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("live").and_then(Value::as_bool).unwrap_or(false))
                .filter(|item| item.get("pointsEnabled").and_then(Value::as_bool) != Some(false))
                .filter(|item| !item.get("watchedToday").and_then(Value::as_bool).unwrap_or(false))
                .filter(|item| {
                    let broadcast = text_of(item.get("broadcastId"));
                    let watched = text_of(item.get("lastWatchedBroadcast"));
                    broadcast.is_empty() || broadcast != watched
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn streak_live_delay() -> std::time::Duration {
    // 8–10 минут с точностью до миллисекунд, каждый раз новое значение
    let min_ms: u64 = 8 * 60 * 1000;
    let span_ms: u64 = 2 * 60 * 1000;
    std::time::Duration::from_millis(min_ms + pseudo_random(span_ms))
}

fn start_streak_scheduler(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        let mut ticks: u64 = 0;
        let first_delay = streak_live_delay();
        log_info(format!(
            "Стрик: проверка эфиров каждые 8–10 мин, первая через {:.2} мин",
            first_delay.as_secs_f64() / 60.0
        ));
        let mut next_live = std::time::Instant::now() + first_delay;
        loop {
        std::thread::sleep(std::time::Duration::from_secs(90));
        ticks += 1;
        if std::time::Instant::now() >= next_live {
            refresh_streak_live();
            let delay = streak_live_delay();
            log_info(format!(
                "Стрик: следующая проверка эфиров через {:.2} мин",
                delay.as_secs_f64() / 60.0
            ));
            next_live = std::time::Instant::now() + delay;
            let _ = app.emit("state", snapshot_from_profile());
        }
        if !streak_flag("enabled", false) {
            *STREAK_PENDING_AT.lock().unwrap() = 0;
            continue;
        }
        log_info("Стрик: тик планировщика");
        let farm_running = STATUS
            .lock()
            .unwrap()
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if farm_running || !STREAK_ACTIVE.lock().unwrap().is_null() {
            log_info(format!("Стрик: пропуск (фарм={farm_running}, активен={})", !STREAK_ACTIVE.lock().unwrap().is_null()));
            continue;
        }
        // пока идёт фарм дропов, новую серию не начинаем: один стрим за раз
        let miner_running = STATUS
            .lock()
            .unwrap()
            .get("running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if miner_running {
            continue;
        }
        let candidates = streak_candidates();
        log_info(format!("Стрик: кандидатов {}", candidates.len()));
        if candidates.is_empty() {
            *STREAK_PENDING_AT.lock().unwrap() = 0;
            continue;
        }
        let watched_today = load_streaks()
            .get("channels")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter(|item| item.get("watchedToday").and_then(Value::as_bool).unwrap_or(false)).count())
            .unwrap_or(0);
        if watched_today >= streak_number("dailyLimit", 5) as usize {
            continue;
        }
        let now = chrono::Utc::now().timestamp();
        let mut pending = STREAK_PENDING_AT.lock().unwrap();
        if *pending == 0 {
            let delay_max = streak_number("delayMaxMinutes", 7).max(1);
            *pending = now + pseudo_random(delay_max * 60) as i64 + 1;
            drop(pending);
            let _ = app.emit("state", snapshot_from_profile());
            continue;
        }
        if now < *pending {
            continue;
        }
        *pending = 0;
        drop(pending);
        let candidate = &candidates[0];
        let login = text_of(candidate.get("login"));
        let channel_id = text_of(candidate.get("id"));
        let seconds = next_duration_seconds();
        let result = start_streak_watch(Some(app.clone()), &login, &channel_id, seconds);
        let _ = app.emit("log", json!({
            "at": "",
            "level": "info",
            "message": format!("Стрик: автозапуск {login} — {result}")
        }));
        let _ = app.emit("state", snapshot_from_profile());
        }
    });
}

fn restart_pubsub(app: &tauri::AppHandle) {
    let token = load_token().unwrap_or_default();
    let user_id = text_of(auth_state().get("userId"));
    if token.is_empty() {
        return;
    }
    if let Some(state) = app.try_state::<MinerState>() {
        if let Some(mut child) = state.pubsub.lock().unwrap().take() {
            let _ = child.kill();
        }
        start_pubsub(app.clone(), &state, token, user_id);
    }
}

#[tauri::command]
async fn streak_stop(app: tauri::AppHandle) -> Value {
    log_info("Стрик: остановка пользователем");
    // вотчер гасим сразу, а запрос баллов (до 2×20 с) уводим из UI-потока:
    // иначе окно замирает на всё время остановки просмотра
    let pending = stop_streak_fast();
    let _ = app.emit("state", snapshot_from_profile());
    if let Some((login, points_before)) = pending {
        let handle = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            finish_streak_session(&login, points_before, Some(handle));
        });
    }
    streak_view()
}

#[tauri::command]
fn streak_snapshot() -> Value {
    streak_view()
}

/// Баланс баллов канала «на текущую минуту» для мини-окна статистики.
#[tauri::command]
async fn streak_points(login: String, force: Option<bool>) -> Value {
    let force = force.unwrap_or(false);
    let login_for_points = login.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        // офлайн-канал: если история свежая — отдаём её и в сеть не идём
        if !force && !streak_balance_stale(&login_for_points) {
            if let Some(balance) = streak_channel_balance(&login_for_points) {
                return Ok((balance, true));
            }
        }
        let token = load_token().ok_or_else(|| "нет входа в Twitch".to_string())?;
        match channel_points_retry(&token, &login_for_points) {
            Some(balance) => {
                streak_save_balance(&login_for_points, balance);
                Ok((balance, false))
            }
            // Twitch не ответил — показываем историю, если она есть
            None => match streak_channel_balance(&login_for_points) {
                Some(balance) => Ok((balance, true)),
                None => Err("не удалось получить баллы канала".to_string()),
            },
        }
    })
    .await
    .unwrap_or_else(|_| Err("не удалось получить баллы канала".to_string()));
    match outcome {
        Ok((balance, cached)) => json!({
            "ok": true,
            "login": login,
            "balance": balance,
            "cached": cached,
            "at": chrono::Utc::now().to_rfc3339()
        }),
        Err(error) => json!({ "login": login, "error": error }),
    }
}

#[tauri::command]
fn streak_settings_save(app: tauri::AppHandle, patch: Value) -> Value {
    log_info(format!("Стрик: настройки {}", patch.to_string()));
    let mut settings = load_settings();
    let mut keeper = settings.get("streakKeeper").cloned().unwrap_or_else(|| json!({}));
    if let (Some(target), Some(source)) = (keeper.as_object_mut(), patch.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    settings["streakKeeper"] = keeper;
    let _ = save_settings(&settings);
    let _ = app.emit("state", snapshot_from_profile());
    streak_view()
}

#[tauri::command]
async fn streak_refresh(app: tauri::AppHandle) -> Value {
    log_info("Стрик: обновление подписок вручную");
    let result = tauri::async_runtime::spawn_blocking(refresh_follows)
        .await
        .unwrap_or_else(|_| Err("не удалось обновить подписки".to_string()));
    if result.is_ok() {
        restart_pubsub(&app);
    }
    let _ = app.emit("state", snapshot_from_profile());
    let _ = app.emit("log", json!({
        "at": "",
        "level": "info",
        "message": match &result {
            Ok(count) => format!("Стрики: подписки обновлены ({count})"),
            Err(error) => format!("Стрики: {error}"),
        }
    }));
    match result {
        Ok(count) => json!({ "ok": true, "count": count }),
        Err(error) => json!({ "error": error }),
    }
}

#[tauri::command]
async fn streak_watch(app: tauri::AppHandle, login: String, channel_id: String, minutes: Option<u64>) -> Value {
    log_info(format!("Стрик: ручной запуск {login}, минуты={minutes:?}"));
    let seconds = match minutes {
        Some(value) if value == 0 => 0,
        Some(value) => value * 60,
        None => next_duration_seconds(),
    };
    // старт делает запрос баллов «до» — не держим на нём UI-поток
    tauri::async_runtime::spawn_blocking(move || start_streak_watch(Some(app), &login, &channel_id, seconds))
        .await
        .unwrap_or_else(|_| json!({ "error": "не удалось запустить просмотр" }))
}

fn start_pubsub(app: tauri::AppHandle, state: &MinerState, token: String, user_id: String) {
    let Some(exe) = pubsub_exe() else {
        log_error("pubsub-svc не найден рядом с приложением");
        let _ = app.emit("log", json!({ "at": "", "level": "warn", "message": "pubsub-svc не найден" }));
        return;
    };
    let mut command = Command::new(&exe);
    command
        .args(["--stdin-token", "--user", &user_id, "--seconds", "86400", "--exit-on-stdin-close", "--topics", &streak_topics()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    hide_console(&mut command);
    let Ok(mut child) = command.spawn() else {
        log_error("pubsub-svc не запустился");
        let _ = app.emit("log", json!({ "at": "", "level": "error", "message": "pubsub-svc не запустился" }));
        return;
    };
    if let Some(stdin) = child.stdin.as_mut() {
        use std::io::Write;
        let _ = writeln!(stdin, "{token}");
    }
    let stdout = child.stdout.take();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    log_warn(format!("pubsub-svc: {line}"));
                }
            }
        });
    }
    *state.pubsub.lock().unwrap() = Some(child);
    let handle = app.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let Some(stdout) = stdout else { return };
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
            match event.get("event").and_then(Value::as_str) {
                Some("RESPONSE") => {
                    let _ = handle.emit("state", snapshot_from_profile());
                }
                Some("message") => {
                    let topic = text_of(event.get("topic"));
                    let payload = text_of(event.get("payload"));
                    if let Some(channel_id) = topic.strip_prefix("video-playback-by-id.") {
                        let parsed: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
                        let kind = text_of(parsed.get("type"));
                        if kind == "stream-up" {
                            streak_mark_live(channel_id, true);
                            push_log("info", format!("Стрик: канал {channel_id} в эфире"));
                            // старт стрима — единственный момент, когда обновляем
                            // историю баланса офлайн-канала
                            let login_for_points = load_streaks()
                                .get("channels")
                                .and_then(Value::as_array)
                                .and_then(|items| {
                                    items.iter().find(|item| text_of(item.get("id")) == channel_id)
                                })
                                .map(|item| text_of(item.get("login")))
                                .unwrap_or_default();
                            if !login_for_points.is_empty() {
                                std::thread::spawn(move || {
                                    streak_refresh_balance(&login_for_points);
                                });
                            }
                            let _ = handle.emit("state", snapshot_from_profile());
                        } else if kind == "stream-down" {
                            streak_mark_live(channel_id, false);
                            let login = load_streaks()
                                .get("channels")
                                .and_then(Value::as_array)
                                .and_then(|items| items.iter().find(|item| text_of(item.get("id")) == channel_id))
                                .map(|item| text_of(item.get("login")))
                                .unwrap_or_default();
                            let active = STREAK_ACTIVE.lock().unwrap().clone();
                            if !login.is_empty() && text_of(active.get("login")) == login && !active.is_null() {
                                log_info(format!("Стрик: {login} закончил эфир — останавливаю просмотр"));
                                stop_streak();
                            }
                            let _ = handle.emit("state", snapshot_from_profile());
                        }
                    }
                    let kind = serde_json::from_str::<Value>(&payload)
                        .ok()
                        .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_default();
                    if topic.starts_with("user-drop-events.") && kind == "drop-progress" {
                        let parsed: Value =
                            serde_json::from_str(&payload).unwrap_or(Value::Null);
                        let data = parsed.get("data").cloned().unwrap_or(Value::Null);
                        let sitewide = data
                            .get("is_sitewide")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if !sitewide {
                            streak_mark_local_drop(
                                &text_of(data.get("channel_id")),
                                &text_of(data.get("drop_id")),
                                data.get("current_progress_min")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(0.0),
                                data.get("required_progress_min")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(0.0),
                            );
                            let _ = handle.emit("state", snapshot_from_profile());
                        }
                    }
                    if kind != "viewcount" {
                        log_info(format!("PubSub {topic} [{kind}]: {}", &payload[..payload.len().min(300)]));
                    }
                }
                _ => {}
            }
        }
    });
}

fn watcher_exe() -> Option<std::path::PathBuf> {
    if let Some(path) = debug_env("DROPFORGE_WATCHER_EXE") {
        let candidate = std::path::PathBuf::from(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("watcher-svc").join("dropforge-watcher-svc.exe"));
            candidates.push(dir.join("native").join("watcher-svc").join("dropforge-watcher-svc.exe"));
            candidates.push(dir.join("resources").join("watcher-svc").join("dropforge-watcher-svc.exe"));
            candidates.push(dir.join("dropforge-watcher-svc.exe"));
        }
    }
    if let Some(found) = candidates.into_iter().find(|candidate| candidate.is_file()) {
        return Some(found);
    }
    let dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|path| path.to_path_buf()))?;
    find_service_exe(&dir.join("_up_"), "dropforge-watcher-svc.exe", 6)
}

/// Ищем исполняемый файл сервиса где угодно рядом с приложением.
fn find_service_exe(dir: &std::path::Path, name: &str, depth: usize) -> Option<std::path::PathBuf> {
    if depth == 0 {
        return None;
    }
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_service_exe(&path, name, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn gql_value(token: &str, operation: &str, hash: &str, variables: Value) -> Option<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .user_agent("Mozilla/5.0 DropForge/1.1")
        .build()
        .new_agent();
    let body = json!([{
        "operationName": operation,
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
        "variables": variables
    }]);
    let mut request = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")
        .header("Content-Type", "text/plain;charset=UTF-8")
        .header("Origin", "https://www.twitch.tv");
    if !token.is_empty() {
        request = request.header("Authorization", &format!("OAuth {token}"));
    }
    let response: Value = request
        .send(body.to_string())
        .ok()?
        .into_body()
        .read_json()
        .ok()?;
    Some(
        response
            .get(0)
            .and_then(|item| item.get("data"))
            .cloned()
            .unwrap_or(Value::Null),
    )
}

/// Живой канал категории с включёнными Drops: берём самого «дешёвого».
/// Кампании с allow.channels: смотреть можно только разрешённый канал.
fn gql_raw(token: &str, query: &str, variables: Value) -> Option<Value> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36")
        .build()
        .new_agent();
    let mut request = agent
        .post("https://gql.twitch.tv/gql")
        .header("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko")
        .header("Content-Type", "application/json")
        .header("Origin", "https://www.twitch.tv");
    if !token.is_empty() {
        request = request.header("Authorization", &format!("OAuth {token}"));
    }
    let response: Value = request
        .send(json!({ "query": query, "variables": variables }).to_string())
        .ok()?
        .body_mut()
        .read_json()
        .ok()?;
    Some(response)
}

/// У кампании есть список разрешённых каналов (не «все каналы категории»).
fn has_allowed_channels(slug: &str) -> bool {
    let Some(cache) = read_json(profile_dir().join("catalog-cache.json")) else { return false };
    let campaigns = cache.get("campaigns").and_then(Value::as_array).cloned().unwrap_or_default();
    campaigns.iter().any(|campaign| {
        let game_slug = campaign.get("game").and_then(|game| game.get("slug")).map(|value| text_of(Some(value))).unwrap_or_default();
        if game_slug != slug {
            return false;
        }
        campaign
            .get("allow")
            .and_then(|allow| allow.get("channels"))
            .and_then(Value::as_array)
            .map(|channels| !channels.is_empty())
            .unwrap_or(false)
    })
}

/// Канал из списка разрешённых, который сейчас реально в эфире.
fn allowed_channel_for(token: &str, slug: &str) -> Option<(String, String)> {
    let cache = read_json(profile_dir().join("catalog-cache.json"))?;
    let campaigns = cache.get("campaigns").and_then(Value::as_array)?;
    let mut candidates: Vec<(String, String)> = Vec::new();
    for campaign in campaigns {
        let game_slug = campaign
            .get("game")
            .and_then(|game| game.get("slug"))
            .map(|value| text_of(Some(value)))
            .unwrap_or_default();
        if game_slug != slug {
            continue;
        }
        let Some(channels) = campaign
            .get("allow")
            .and_then(|allow| allow.get("channels"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for channel in channels {
            let id = text_of(channel.get("id"));
            let name = text_of(channel.get("name"));
            if !id.is_empty() && !name.is_empty() && !candidates.iter().any(|(_, login)| login == &name) {
                candidates.push((id, name));
            }
        }
    }
    // проверяем живость пачками по 20: у Twitch нет массового фильтра по списку каналов
    for chunk in candidates.chunks(20) {
        let mut query = String::from("query {");
        for (index, (_, login)) in chunk.iter().enumerate() {
            query.push_str(&format!(" a{index}: user(login:\"{login}\") {{ stream {{ id }} }}",));
        }
        query.push_str(" }");
        let Some(response) = gql_raw(token, &query, json!({})) else { continue };
        let Some(data) = response.get("data") else { continue };
        for (index, (id, login)) in chunk.iter().enumerate() {
            let live = data
                .get(format!("a{index}"))
                .and_then(|user| user.get("stream"))
                .map(|stream| !stream.is_null())
                .unwrap_or(false);
            if live {
                return Some((id.clone(), login.clone()));
            }
        }
    }
    None
}

fn pick_channel(token: &str, slug: &str) -> Option<(String, String)> {
    // локальная кампания канала: смотрим именно этот канал
    if let Some(login) = slug.strip_prefix("local:") {
        let id = channel_id_by_login(login)?;
        return Some((id, login.to_string()));
    }
    // до 2 декабря у GTA VI приоритет — канал bratishkinoff, если он в эфире
    if slug == "grand-theft-auto-vi" {
        let deadline = chrono::DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z")
            .map(|value| value.with_timezone(&chrono::Utc))
            .ok();
        let now = chrono::Utc::now();
        if deadline.map(|value| now < value).unwrap_or(false) {
            let query = "query($login:String!){user(login:$login){id stream{id}}}";
            if let Some(response) = gql_raw(token, query, json!({ "login": "bratishkinoff" })) {
                let user = response.get("data").and_then(|data| data.get("user"));
                let live = user
                    .and_then(|user| user.get("stream"))
                    .map(|stream| !stream.is_null())
                    .unwrap_or(false);
                let id = text_of(user.and_then(|user| user.get("id")));
                if live && !id.is_empty() {
                    return Some((id, String::from("bratishkinoff")));
                }
            }
        }
    }
    // кампания, ограниченная списком каналов: берём первый из разрешённых
    let restricted = has_allowed_channels(slug);
    if let Some(found) = allowed_channel_for(token, slug) {
        return Some(found);
    }
    // если список есть, но никто не в эфире — чужие каналы не помогут: прогресс не засчитают
    if restricted {
        return None;
    }
    // сначала ищем каналы с включёнными Drops, затем любые живые в категории:
    // у кампаний-наград (QUEST_REWARD) фильтр DROPS_ENABLED часто не выставлен
    for filters in [json!(["DROPS_ENABLED"]), json!([])] {
        let data = gql_value(
            token,
            "DirectoryPage_Game",
            "86bcceb4e8b1a51256ff8eed8bd8aae4acacf80d737efe904f84f3aeadf8cafd",
            json!({
                "limit": 30,
                "slug": slug,
                "imageWidth": 50,
                "includeCostreaming": false,
                "options": {
                    "broadcasterLanguages": [],
                    "freeformTags": Value::Null,
                    "includeRestricted": ["SUB_ONLY_LIVE"],
                    "recommendationsContext": { "platform": "web" },
                    "sort": "RELEVANCE",
                    "systemFilters": filters,
                    "tags": []
                },
                "sortTypeIsRecency": false
            }),
        );
        let Some(data) = data else { continue };
        let Some(edges) = data
            .get("game")
            .and_then(|game| game.get("streams"))
            .and_then(|streams| streams.get("edges"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let mut channels: Vec<(i64, String, String)> = edges
            .iter()
            .filter_map(|edge| {
                let node = edge.get("node")?;
                let broadcaster = node.get("broadcaster")?;
                let id = text_of(broadcaster.get("id"));
                let login = text_of(broadcaster.get("login"));
                if id.is_empty() || login.is_empty() {
                    return None;
                }
                let viewers = node.get("viewersCount").and_then(Value::as_i64).unwrap_or(0);
                Some((viewers, id, login))
            })
            .collect();
        channels.sort_by_key(|(viewers, _, _)| *viewers);
        if let Some(found) = channels.first().map(|(_, id, login)| (id.clone(), login.clone())) {
            return Some(found);
        }
    }
    None
}

/// Следующая игра из очереди: перезапускаем вотчер, пока есть варианты.
fn advance_game(app: Option<tauri::AppHandle>) {
    std::thread::sleep(std::time::Duration::from_secs(5));
    let games = GAMES.lock().unwrap().clone();
    if games.len() <= 1 {
        log_info("Ротация: одна игра в очереди — остаюсь");
        return;
    }
    let mut index = GAME_INDEX.lock().unwrap();
    *index = (*index + 1) % games.len();
    let slug = games[*index].clone();
    drop(index);
    log_info(format!("Ротация: переключаюсь на {slug}"));
    let result = start_miner(app, &slug);
    eprintln!("rotation: {result}");
}

fn start_miner(app: Option<tauri::AppHandle>, slug: &str) -> Value {
    start_miner_on(app, slug, None)
}

/// preferred — канал, который смотрели до перезапуска: если он ещё в эфире,
/// возвращаемся на него, иначе берём любой живой канал кампании.
fn start_miner_on(app: Option<tauri::AppHandle>, slug: &str, preferred: Option<&str>) -> Value {
    let token = load_token().unwrap_or_default();
    let Some(exe) = watcher_exe() else {
        log_error("Фарм: watcher-svc не найден");
        return json!({ "error": "watcher-svc не найден рядом с приложением" });
    };
    let preferred_channel = preferred
        .filter(|login| !login.is_empty())
        .filter(|login| channel_is_live(login))
        .and_then(|login| channel_id_by_login(login).map(|id| (id, login.to_string())));
    // локальная кампания: смотрим сам канал, а не ищем его по категории
    let channel = if let Some(found) = preferred_channel {
        Some(found)
    } else if let Some(local) = slug.strip_prefix("local:") {
        let login = local.to_string();
        match channel_id_by_login(&login) {
            Some(id) => Some((id, login)),
            None => None,
        }
    } else {
        pick_channel(&token, slug)
    };
    let Some((channel_id, login)) = channel else {
        let message = if has_allowed_channels(slug) {
            format!("нет живых каналов: у кампании {slug} свой список стримеров, сейчас никто не в эфире")
        } else {
            format!("нет живых каналов с Drops для {slug}")
        };
        log_warn(format!("Фарм: {}", message));
        return json!({ "error": message });
    };

    // Один стрим за раз: автофарм баллов и фарм дропов не должны идти
    // одновременно — иначе Twitch видит два канала и время считается не туда.
    if let Some((streak_login, streak_points)) = stop_streak_fast() {
        log_info(format!(
            "Стрик: остановлен {streak_login} — начат фарм дропов ({slug})"
        ));
        std::thread::spawn(move || finish_streak_session(&streak_login, streak_points, None));
    }

    let mut guard = CHILD.lock().unwrap();
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
    }
    let minutes = debug_env("DROPFORGE_WATCH_MINUTES").unwrap_or_else(|| "1440".to_string());
    let interval = debug_env("DROPFORGE_TICK_INTERVAL").unwrap_or_else(|| "60".to_string());
    let mut command = Command::new(&exe);
    command
        .args([
            "--channel",
            &login,
            "--channel-id",
            &channel_id,
            "--stdin-token",
            "--minutes",
            &minutes,
            "--interval",
            &interval,
            "--exit-on-stdin-close",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    hide_console(&mut command);

    let is_local_campaign = slug.starts_with("local:");
    let watch_generation = {
        let mut generation = WATCH_GEN.lock().unwrap();
        *generation += 1;
        *generation
    };
    *LAST_TICK.lock().unwrap() = Some(std::time::Instant::now());
    match command.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            let slug_owned = slug.to_string();
            // токен уходит в stdin: в списке процессов его не видно
            if let Some(stdin) = child.stdin.as_mut() {
                use std::io::Write;
                let _ = writeln!(stdin, "{token}");
            }
            if let Some(stdout) = child.stdout.take() {
                let handle = app.clone();
                let login_for_thread = login.clone();
                std::thread::spawn(move || {
                    use std::io::BufRead;
                    let reader = std::io::BufReader::new(stdout);
                    let tick_limit = debug_env("DROPFORGE_TICKS").and_then(|value| value.parse::<usize>().ok());
                    let mut ticks = 0usize;
                    for line in reader.lines().map_while(Result::ok) {
                        let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
                        if event.get("event").and_then(Value::as_str) != Some("tick") {
                            continue;
                        }
                        let minutes = event
                            .get("progress")
                            .and_then(|progress| progress.get("currentMinutesWatched"))
                            .and_then(Value::as_f64);
                        // прогресс: обновляем минуты и отдаём снимок в UI
                        record_watch_minute(&slug_owned, 1.0);
                        bump_gta_day(&slug_owned, 1.0);
                        if progress_refresh_due() {
                            let _ = refresh_progress();
                        }
                        let drop_id = event
                            .get("progress")
                            .and_then(|progress| progress.get("dropID"))
                            .map(|value| text_of(Some(value)))
                            .unwrap_or_default();
                        *LAST_TICK.lock().unwrap() = Some(std::time::Instant::now());
                        if let Some(minutes) = minutes {
                            record_watch_progress(&slug_owned, &drop_id, minutes);
                        }
                        if let Some(handle) = &handle {
                            let _ = handle.emit("state", snapshot_from_profile());
                        }
                        ticks += 1;
                        if handle.is_none() {
                            println!("tick: {line}");
                            if let Some(limit) = tick_limit {
                                if ticks >= limit {
                                    println!("ticks limit reached");
                                    std::process::exit(0);
                                }
                            }
                        }
                        if let Some(handle) = &handle {
                            let category = event
                                .get("progress")
                                .and_then(|progress| progress.get("game"))
                                .map(|game| text_of(Some(game)))
                                .unwrap_or_default();
                            let scope = if is_local_campaign { "локальная" } else { "глобальная" };
                            let _ = handle.emit("progress", json!({ "channel": login_for_thread, "game": category.clone(), "scope": scope }));
                            let category_label = if category.is_empty() {
                                String::from("категория неизвестна")
                            } else {
                                category.clone()
                            };
                            let message = match minutes {
                                Some(value) => format!("Смотрю {login_for_thread} · {category_label} · {scope} · {value:.0} мин"),
                                None => format!("Смотрю {login_for_thread} · {category_label} · {scope}"),
                            };
                            let _ = handle.emit("log", json!({ "at": "", "level": "info", "message": message }));
                            let _ = handle.emit("progress", json!({
                                "channel": login_for_thread,
                                "currentMinutes": minutes,
                                "dropId": event.get("progress").and_then(|progress| progress.get("dropID")),
                            }));
                        }
                    }
                    let stopping = *STOPPING.lock().unwrap();
                    let current_generation = *WATCH_GEN.lock().unwrap();
                    // если вотчер уже заменили (другая игра/канал) — это не «стрим закончился»
                    if !stopping && current_generation == watch_generation {
                        if let Some(handle) = &handle {
                            let _ = handle.emit("log", json!({ "at": "", "level": "info", "message": "Стрим закончился — беру следующую игру" }));
                        }
                        push_log("info", "Стрим закончился — беру следующую игру".to_string());
                        advance_game(handle.clone());
                    }
                });
            }
            *guard = Some(child);
            let scope = if is_local_campaign { "локальная кампания" } else { "глобальная кампания" };
            let message = format!("Смотрю {login} · {scope}");
            log_info(format!("Вотчер: смотрю {login} · {slug} · pid {pid}"));
            save_farm_state(true, slug, &login);
            *STATUS.lock().unwrap() = json!({
                "state": "watching",
                "running": true,
                "message": message.clone(),
                "channel": { "login": login.clone(), "url": format!("https://twitch.tv/{login}") },
                "game": slug,
            });
            push_log("info", message);
            if let Some(handle) = &app {
                let _ = handle.emit("state", snapshot_from_profile());
            }
            json!({ "ok": true, "pid": pid, "channel": login })
        }
        Err(error) => json!({ "error": format!("не удалось запустить watcher-svc: {error}") }),
    }
}

fn stop_miner() -> Value {
    log_info("Фарм: остановка");
    save_farm_state(false, "", "");
    *STOPPING.lock().unwrap() = true;
    let mut guard = CHILD.lock().unwrap();
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
    }
    *STATUS.lock().unwrap() = json!({
        "state": "idle",
        "running": false,
        "message": "Автофарм остановлен",
        "channel": Value::Null,
        "game": Value::Null,
    });
    push_log("info", "Автофарм остановлен".to_string());
    json!({ "ok": true })
}

fn log_file_path() -> PathBuf {
    profile_dir().join("logs").join("app.log")
}

fn write_log_line(level: &str, message: &str) {
    let dir = profile_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("app.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 2_000_000 {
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

fn status_value() -> Value {
    let current = STATUS.lock().unwrap().clone();
    if current.is_null() {
        json!({ "state": "idle", "running": false, "message": "Готов к работе", "channel": null, "game": null })
    } else {
        current
    }
}

fn auth_state() -> Value {
    if let Some(cached) = AUTH_CACHE.lock().unwrap().clone() {
        return cached;
    }
    let state = read_json(auth_path()).unwrap_or(Value::Null);
    *AUTH_CACHE.lock().unwrap() = Some(state.clone());
    state
}

fn set_auth_state(state: Value) {
    *AUTH_CACHE.lock().unwrap() = Some(state);
}

fn snapshot_from_profile() -> Value {
    let profile = profile_dir();
    let cache = read_json(profile.join("catalog-cache.json")).unwrap_or(Value::Null);
    let auth = read_json(profile.join("auth.json")).unwrap_or(Value::Null);
    let settings = read_json(profile.join("settings.json")).unwrap_or(Value::Null);

    let progress = read_json(progress_path()).unwrap_or(Value::Null);
    let minutes = progress.get("drops").cloned().unwrap_or(Value::Null);

    let campaigns: Vec<Value> = cache
        .get("campaigns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|raw| {
            let mut view = campaign_view(raw);
            if let Some(drops) = view.get_mut("drops").and_then(Value::as_array_mut) {
                for drop in drops.iter_mut() {
                    let drop_id = text_of(drop.get("id"));
                    let Some(state) = minutes.get(&drop_id) else { continue };
                    let current = state.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    let required = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    let claimed = state.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
                    let progress_ratio = if required > 0.0 { (current / required).min(1.0) } else { 0.0 };
                    drop["currentMinutes"] = json!(current);
                    drop["remainingMinutes"] = json!((required - current).max(0.0));
                    drop["progress"] = json!(progress_ratio);
                    drop["isClaimed"] = json!(claimed);
                    drop["canClaim"] = json!(!claimed && current >= required && required > 0.0);
                }
            }
            view
        })
        .collect();

    let now = chrono::Utc::now();
    let campaigns: Vec<Value> = campaigns
        .into_iter()
        .map(|mut campaign| {
            let expired = campaign
                .get("endsAt")
                .and_then(Value::as_str)
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&chrono::Utc) < now)
                .unwrap_or(false);
            campaign["expired"] = json!(expired);
            campaign
        })
        .filter(|campaign| campaign.get("expired").and_then(Value::as_bool) != Some(true))
        .collect();

    let mut games: Map<String, Value> = Map::new();
    let mut drops_total = 0usize;
    for campaign in &campaigns {
        let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        if slug.is_empty() {
            continue;
        }
        let campaign_drops = campaign
            .get("drops")
            .and_then(Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0);
        drops_total += campaign_drops;
        let entry = games.entry(slug.clone()).or_insert_with(|| {
            json!({
                "slug": slug,
                "name": campaign.get("game").and_then(|game| game.get("name")),
                "boxArtUrl": campaign.get("game").and_then(|game| game.get("boxArtUrl")),
                "campaignIds": [],
                "totalDrops": 0,
                "claimedDrops": 0,
                "endsAt": campaign.get("endsAt"),
                "active": true,
                "canEarn": true,
                "selected": false,
                "pinned": false,
                "farming": false,
                "rewardOnly": campaign.get("reward").and_then(Value::as_bool).unwrap_or(false),
            })
        });
        if let Some(ids) = entry.get_mut("campaignIds").and_then(Value::as_array_mut) {
            if let Some(id) = campaign.get("id").cloned() {
                ids.push(id);
            }
        }
        let total = entry.get("totalDrops").and_then(Value::as_u64).unwrap_or(0);
        entry["totalDrops"] = json!(total + campaign_drops as u64);
    }

    let selected: Vec<String> = settings
        .get("games")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|value| text_of(Some(value)))
        .collect();
    let pinned: Vec<String> = settings
        .get("pinned")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|value| text_of(Some(value)))
        .collect();
    // обложка: у кампаний из инвентаря её может не быть, берём у любой кампании той же игры
    let mut art_by_slug: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for campaign in &campaigns {
        let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        let art = text_of(campaign.get("game").and_then(|game| game.get("boxArtUrl")));
        if !slug.is_empty() && !art.is_empty() {
            art_by_slug.entry(slug).or_insert(art);
        }
    }
    let games: Vec<Value> = games
        .into_values()
        .map(|mut game| {
            let slug = text_of(game.get("slug"));
            let chosen = selected.iter().any(|item| item == &slug);
            let starred = pinned.iter().any(|item| item == &slug);
            game["selected"] = json!(chosen);
            game["pinned"] = json!(starred);
            if text_of(game.get("boxArtUrl")).is_empty() {
                if let Some(art) = art_by_slug.get(&slug) {
                    game["boxArtUrl"] = json!(art);
                }
            }
            game
        })
        .collect();

    let tauri_auth = auth_state();
    let mut stats = (0usize, 0usize, 0f64);
    for campaign in &campaigns {
        for drop in campaign.get("drops").and_then(Value::as_array).cloned().unwrap_or_default() {
            let claimed = drop.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
            let current = drop.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0);
            stats.2 += current;
            if claimed {
                stats.0 += 1;
            }
            if drop.get("canClaim").and_then(Value::as_bool).unwrap_or(false) {
                stats.1 += 1;
            }
        }
    }

    // какая кампания и игра сейчас фармятся
    let current = STATUS.lock().unwrap().clone();
    let running = current.get("running").and_then(Value::as_bool).unwrap_or(false);
    let farming_slug = if running {
        text_of(current.get("game"))
    } else {
        String::new()
    };
    let mut newest: std::collections::HashMap<String, (chrono::DateTime<chrono::Utc>, String)> =
        std::collections::HashMap::new();
    for campaign in &campaigns {
        let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        if slug.is_empty() {
            continue;
        }
        let start = campaign
            .get("startsAt")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc))
            .unwrap_or(now);
        let id = text_of(campaign.get("id"));
        let entry = newest.entry(slug).or_insert((start, String::new()));
        if start >= entry.0 {
            *entry = (start, id);
        }
    }

    let campaigns: Vec<Value> = campaigns
        .into_iter()
        .map(|mut campaign| {
            let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
            let id = text_of(campaign.get("id"));
            let is_newest = newest.get(&slug).map(|entry| entry.1 == id).unwrap_or(false);
            if !farming_slug.is_empty() && slug == farming_slug && is_newest {
                campaign["farming"] = json!(true);
                campaign["selected"] = json!(true);
            }
            campaign
        })
        .collect();
    let games: Vec<Value> = games
        .into_iter()
        .map(|mut game| {
            let slug = text_of(game.get("slug"));
            if !farming_slug.is_empty() && slug == farming_slug {
                game["farming"] = json!(true);
            }
            game
        })
        .collect();

    // бейджи профиля: дропсы с наградой типа BADGE
    let claimed_ids: std::collections::HashSet<String> = progress
        .get("claimedBenefits")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|value| text_of(Some(value))).collect())
        .unwrap_or_default();
    let owned_titles: std::collections::HashSet<String> = progress
        .get("availableBadges")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(item.get("title"))).collect())
        .unwrap_or_default();
    let earned_titles: std::collections::HashSet<String> = progress
        .get("earnedRewards")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(item.get("name"))).collect())
        .unwrap_or_default();
    let mut badges: Vec<Value> = Vec::new();
    for campaign in &campaigns {
        let campaign_name = text_of(campaign.get("name"));
        let campaign_id = text_of(campaign.get("id"));
        let game_slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        let game_name = text_of(campaign.get("game").and_then(|game| game.get("name")));
        let campaign_url = text_of(campaign.get("webUrl"));
        let campaign_has_paid = campaign
            .get("drops")
            .and_then(Value::as_array)
            .map(|drops| {
                drops.iter().any(|drop| {
                    let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0);
                    let minutes = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    subs > 0.0 || minutes <= 0.0
                })
            })
            .unwrap_or(false);
        for drop in campaign.get("drops").and_then(Value::as_array).cloned().unwrap_or_default() {
            let minutes = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
            let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0);
            for benefit in drop.get("benefits").and_then(Value::as_array).cloned().unwrap_or_default() {
                let is_badge_type = text_of(benefit.get("type")) == "BADGE";
                let badge_flag = benefit.get("badge").and_then(Value::as_bool).unwrap_or(false);
                if !is_badge_type && !badge_flag {
                    continue;
                }
                let benefit_id = text_of(benefit.get("id"));
                let badge_name = text_of(benefit.get("name"));
                if badge_name.to_lowercase().contains("iguana") {
                    continue;
                }
                // этот бейдж сейчас не выдаётся — не показываем мёртвую кнопку «Фармить»
                if badge_name.to_lowercase().contains("themed poke ball") {
                    continue;
                }
                let claimed = claimed_ids.contains(&benefit_id) || owned_titles.contains(&badge_name);
                let paid = subs > 0.0 || minutes <= 0.0;
                // кампания могла быть объявлена заранее: до её старта бейдж ещё
                // не выдают, и фармить его бессмысленно
                let started = campaign
                    .get("startsAt")
                    .and_then(Value::as_str)
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                    .map(|value| value.with_timezone(&chrono::Utc) <= chrono::Utc::now())
                    .unwrap_or(true);
                // status в стороннем фиде отстаёт от реальности: Twitch открывает
                // кампанию по времени старта, поэтому ориентируемся только на даты
                // «финальная награда» — только для самой кампании GTA6 и не для
                // подписочных бейджей (у них своё условие)
                let final_reward = campaign_has_paid
                    && (campaign_name.to_lowercase().contains("gtavi")
                        || game_name.to_lowercase().contains("grand theft auto"));
                let note = if final_reward && subs <= 0.0 {
                    "финальная награда кампании: нужны все награды, включая платные"
                } else {
                    ""
                };
                let prereq = evolution_prereq(&badge_name);
                let evolution_ready = prereq
                    .map(|required| {
                        owned_titles.contains(required) || earned_titles.contains(required)
                    })
                    .unwrap_or(false);
                let evolution_note = match prereq {
                    Some(required) if evolution_ready => {
                        format!("эволюция: {required} уже есть в профиле — можно получать")
                    }
                    Some(required) => format!("эволюция: нужен {required} — в профиле его нет"),
                    None => String::new(),
                };
                let note = if !started {
                    "кампания ещё не началась".to_string()
                } else if evolution_note.is_empty() {
                    note.to_string()
                } else {
                    evolution_note
                };
                let blocked_evolution = prereq.map(|_| !evolution_ready).unwrap_or(false);
                // финальная награда кампании с платными дропами бесплатно не выдаётся;
                // обычные watch-дропы рядом с подписочными при этом остаются доступными
                let blocked_paid = final_reward && minutes > 0.0 && subs <= 0.0;
                let available =
                    started && !paid && minutes > 0.0 && !blocked_evolution && !blocked_paid;
                badges.push(json!({
                    "id": benefit_id,
                    "name": benefit.get("name"),
                    "evolution": prereq.is_some(),
                    "evolutionRequires": prereq.unwrap_or_default(),
                    "evolutionReady": evolution_ready,
                    "imageUrl": benefit.get("imageUrl"),
                    "campaignId": campaign_id,
                    "campaign": campaign_name,
                    "gameSlug": game_slug,
                    "game": game_name,
                    "requiredMinutes": minutes,
                    "requiredSubs": subs,
                    "paid": paid,
                    "available": available,
                    "note": note,
                    "webUrl": campaign_url,
                    "claimed": claimed,
                    "startsAt": campaign.get("startsAt"),
                    "endsAt": campaign.get("endsAt"),
                    "local": campaign.get("local").and_then(Value::as_bool).unwrap_or(false),
                }));
            }
        }
    }
    // один и тот же бейдж может выдаваться несколькими дропами — оставляем одну строку
    {
        let mut unique: Vec<Value> = Vec::new();
        let key = |item: &Value| {
            format!(
                "{}|{}",
                text_of(item.get("id")),
                text_of(item.get("name"))
            )
        };
        for badge in badges {
            let id = key(&badge);
            match unique.iter_mut().find(|item| key(item) == id) {
                Some(existing) => {
                    if badge.get("claimed").and_then(Value::as_bool).unwrap_or(false) {
                        existing["claimed"] = json!(true);
                    }
                    if badge.get("available").and_then(Value::as_bool).unwrap_or(false) {
                        existing["available"] = json!(true);
                    }
                }
                None => unique.push(badge),
            }
        }
        badges = unique;
    }

    // коллекции наградных кампаний: сундуки за просмотр и подписки
    let earned_list = progress.get("earnedRewards").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut collections: Vec<Value> = Vec::new();
    for campaign in &campaigns {
        let campaign_id = text_of(campaign.get("id"));
        let campaign_earned_names: Vec<String> = earned_list
            .iter()
            .filter(|entry| text_of(entry.get("campaignId")) == campaign_id)
            .map(|entry| text_of(entry.get("name")))
            .collect();
        let watch_ids: Vec<String> = campaign
            .get("watchRewardIds")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(|item| text_of(Some(item))).collect())
            .unwrap_or_default();
        let sub_ids: Vec<String> = campaign
            .get("subRewardIds")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(|item| text_of(Some(item))).collect())
            .unwrap_or_default();
        if watch_ids.is_empty() && sub_ids.is_empty() {
            continue;
        }
        let mut chests = 0usize;
        let mut subs = 0usize;
        let mut final_earned = false;
        for entry in &earned_list {
            if text_of(entry.get("campaignId")) != campaign_id {
                continue;
            }
            let item_id = text_of(entry.get("itemId"));
            if watch_ids.iter().any(|id| id == &item_id) {
                chests += 1;
            }
            if sub_ids.iter().any(|id| id == &item_id) {
                subs += 1;
            }
            if text_of(entry.get("name")).to_lowercase().contains("iguana") {
                final_earned = true;
            }
        }
        let campaign_name = text_of(campaign.get("name"));
        let is_gta = campaign_name.to_lowercase().contains("gtavi");
        let available: Vec<Value> = progress
            .get("availableBadges")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if is_gta {
            // у наградных «сундуков» в earned лежат их содержимые, поэтому считаем по именам
            let chain_names = ["Purple Chain", "Bronze Chain", "Silver Chain", "Gold Chain", "Diamond Chain", "Miami Chain"];
            let sub_names = ["Welcome 2 Miami", "Scored Big", "Bleed Miami", "BustedPlz", "DinoBusted", "SabaBusted"];
            let mut chain_flags: Vec<bool> = chain_names.iter().map(|_| false).collect();
            let mut sub_count = 0usize;
            for entry in &earned_list {
                if text_of(entry.get("campaignId")) != campaign_id {
                    continue;
                }
                let name = text_of(entry.get("name"));
                if let Some(index) = chain_names.iter().position(|chain| *chain == name) {
                    chain_flags[index] = true;
                }
                if sub_names.iter().any(|sub| *sub == name) {
                    sub_count += 1;
                }
            }
            // точные данные из профиля: setID цепочек
            let chain_sets = ["purple-chain", "bronze-chain", "silver-chain", "gold-chain", "diamond-chain", "miami-chain"];
            let owned: Vec<&Value> = available
                .iter()
                .filter(|badge| {
                    let set = text_of(badge.get("setID"));
                    chain_sets.iter().any(|known| *known == set)
                })
                .collect();
            if !owned.is_empty() {
                for index in 0..chain_names.len() {
                    chain_flags[index] = owned.iter().any(|badge| text_of(badge.get("setID")) == chain_sets[index]);
                }
            }
            chests = chain_flags.iter().filter(|value| **value).count();
            subs = sub_count;
            let game_slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let watch_days = load_settings();
            let bucket = watch_days
                .get("watchDays")
                .and_then(|days| days.get(&game_slug))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let today_minutes = bucket.get(&today).and_then(Value::as_f64).unwrap_or(0.0);
            let days_done = bucket.values().filter(|value| value.as_f64().unwrap_or(0.0) >= 60.0).count();
            let mut settings_snapshot = watch_days.clone();
            let manual_closed = settings_snapshot
                .get("closedDays")
                .and_then(|days| days.get(&game_slug))
                .map(|value| text_of(Some(value)) == today)
                .unwrap_or(false);
            let seen_before = settings_snapshot
                .get("chainsSeen")
                .and_then(|days| days.get(&game_slug))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as usize;
            let day_closed = manual_closed || today_minutes >= 60.0 || chests > seen_before;
            // пишем настройки только когда число цепочек реально изменилось:
            // иначе каждый снимок перезаписывает settings.json и зацикливает опрос UI
            if chests != seen_before {
                if let Some(root) = settings_snapshot.as_object_mut() {
                    let seen = root.entry("chainsSeen").or_insert_with(|| json!({}));
                    if let Some(map) = seen.as_object_mut() {
                        map.insert(game_slug.clone(), json!(chests));
                    }
                    let _ = save_settings(&settings_snapshot);
                }
            }
            // Twitch не отдаёт цепочки в API — разрешаем отметить вручную
            let manual = load_settings()
                .get("gtaChains")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 6.0) as usize;
            if manual > chests {
                chests = manual;
                for index in 0..chain_flags.len() {
                    chain_flags[index] = index < manual;
                }
            }
            let mut chains: Vec<Value> = Vec::new();
            for (index, name) in chain_names.iter().enumerate() {
                let image = available
                    .iter()
                    .find(|badge| text_of(badge.get("setID")) == chain_sets[index])
                    .and_then(|badge| badge.get("imageURL"))
                    .cloned()
                    .unwrap_or(Value::Null);
                chains.push(json!({ "name": name, "earned": chain_flags[index], "imageUrl": image }));
            }
            collections.push(json!({
                "campaignId": campaign_id,
                "campaign": campaign_name,
                "gameSlug": campaign.get("game").and_then(|game| game.get("slug")),
                "chests": chests,
                "chestsTotal": 6,
                "subs": subs,
                "subsTotal": 6,
                "finalEarned": final_earned,
                "chains": chains,
                "earnedNames": campaign_earned_names,
                "todayMinutes": today_minutes,
                "daysDone": days_done,
                "dayClosed": day_closed,
                "gtaDay": watch_days.get("gtaDay").cloned().unwrap_or(Value::Null),
            }));
            continue;
        }
        let mut chains: Vec<Value> = Vec::new();
        let _ = &mut chains;
        collections.push(json!({
            "campaignId": campaign_id,
            "campaign": campaign_name,
            "gameSlug": campaign.get("game").and_then(|game| game.get("slug")),
            "chests": chests,
            "chestsTotal": watch_ids.len().min(6),
            "subs": subs,
            "subsTotal": sub_ids.len().min(6),
            "finalEarned": final_earned,
            "chains": chains,
            "earnedNames": campaign_earned_names,
        }));
    }
    let logged_in = auth.get("token").is_some() || tauri_auth.get("token").is_some();
    let login = if tauri_auth.get("login").is_some() {
        text_of(tauri_auth.get("login"))
    } else {
        text_of(auth.get("login"))
    };

    json!({
        "ready": true,
        "auth": {
            "loggedIn": logged_in,
            "user": if logged_in {
                json!({
                    "id": tauri_auth.get("userId").or_else(|| auth.get("userId")),
                    "login": login,
                    "displayName": login,
                    "avatarUrl": tauri_auth.get("avatarUrl").or_else(|| auth.get("avatarUrl")).cloned().unwrap_or(Value::Null)
                })
            } else {
                Value::Null
            },
            "profile": auth.get("profileKey"),
            "tokenPreview": Value::Null,
        },
        "status": status_value(),
        "settingsError": SETTINGS_ERROR.lock().unwrap().clone(),
        "systemLanguage": system_language(),
        "language": effective_language(&load_settings()),
        "pubsub": "offline",
        "streak": streak_view(),
        "lastRefresh": cache.get("at"),
        "settings": {
            "games": settings.get("games").cloned().unwrap_or(json!([])),
            "pinned": settings.get("pinned").cloned().unwrap_or(json!([])),
            "minimizeToTray": settings.get("minimizeToTray").cloned().unwrap_or(json!(true)),
            "sendSpadeEvents": settings.get("sendSpadeEvents").cloned().unwrap_or(json!(true)),
            "autoClaim": settings.get("autoClaim").cloned().unwrap_or(json!(true)),
            "refreshMinutes": settings.get("refreshMinutes").cloned().unwrap_or(json!(10)),
            "priorityMode": settings.get("priorityMode").cloned().unwrap_or(json!("ending-soonest")),
            "localChannel": settings.get("localChannel").cloned().unwrap_or(json!("")),
            "localCheck": settings.get("localCheck").cloned().unwrap_or(Value::Null),
            "dropsTab": settings.get("dropsTab").cloned().unwrap_or(json!("global")),
            "resumeMinutes": settings.get("resumeMinutes").cloned().unwrap_or(json!(15)),
            "autoBadges": settings.get("autoBadges").cloned().unwrap_or(json!(true)),
        },
        "stats": {
            "games": games.len(),
            "campaigns": campaigns.len(),
            "drops": drops_total,
            "claimed": stats.0,
            "claimable": stats.1,
            "minutesEarned": stats.2,
        },
        "games": games,
        "campaigns": campaigns,
        "logs": LOGS.lock().unwrap().clone(),
        "badges": badges,
        "collections": collections,
        "watch": progress.get("watch").cloned().unwrap_or(Value::Null),
        "legacy": legacy_state(),
        "device": DEVICE.lock().unwrap().clone(),
        "catalog": Value::Null,
        "demo": false,
        "platform": std::env::consts::OS,
    })
}

/// Минуты из тика вотчера: кампании может не быть в каталоге, но прогресс показать надо.
fn record_watch_progress(slug: &str, drop_id: &str, minutes: f64) {
    if slug.is_empty() || drop_id.is_empty() {
        return;
    }
    let mut progress = read_json(progress_path()).unwrap_or_else(|| json!({}));
    let Some(root) = progress.as_object_mut() else { return };
    let at = chrono::Utc::now().to_rfc3339();
    // at — время последнего обновления прогресса, его же читает диагностика
    root.insert("at".into(), json!(at.clone()));
    root.insert(
        "watch".into(),
        json!({ "game": slug, "dropId": drop_id, "currentMinutes": minutes, "at": at }),
    );
    let drops = root.entry("drops").or_insert_with(|| json!({}));
    if let Some(map) = drops.as_object_mut() {
        // у дропа уже может быть настоящая кампания из инвентаря — её не теряем
        let existing = map.get(drop_id).cloned();
        let campaign_id = existing
            .as_ref()
            .and_then(|value| value.get("campaignId").cloned())
            .unwrap_or(Value::Null);
        let required = existing
            .as_ref()
            .and_then(|value| value.get("requiredMinutes").cloned())
            .unwrap_or(Value::Null);
        let claimed = existing
            .as_ref()
            .and_then(|value| value.get("isClaimed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let instance_id = existing
            .as_ref()
            .and_then(|value| value.get("instanceId").cloned())
            .unwrap_or(Value::Null);
        map.insert(
            drop_id.to_string(),
            json!({
                "campaignId": campaign_id,
                "currentMinutes": minutes,
                "requiredMinutes": required,
                "isClaimed": claimed,
                "instanceId": instance_id,
                "game": slug,
            }),
        );
    }
    if let Ok(text) = serde_json::to_string(&progress) {
        let _ = write_atomic(progress_path(), text);
    }
}

fn farm_state_path() -> PathBuf {
    profile_dir().join("farm-state.json")
}

fn save_farm_state(running: bool, game: &str, channel: &str) {
    let payload = json!({
        "running": running,
        "game": game,
        "channel": channel,
        "at": chrono::Utc::now().to_rfc3339(),
    });
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = write_atomic(farm_state_path(), text);
    }
}

fn settings_path() -> PathBuf {
    profile_dir().join("settings.json")
}

fn load_settings() -> Value {
    let path = settings_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        // BOM появляется, если файл правили в Блокноте: без него JSON не разбирается
        // и живая конфигурация считалась бы повреждённой и затиралась дефолтами
        let text = text.trim_start_matches('\u{feff}');
        match serde_json::from_str::<Value>(text) {
            Ok(value) if value.is_object() => return value,
            Ok(_) => {}
            Err(error) => {
                let backup = profile_dir().join(format!(
                    "settings.corrupt-{}.json",
                    chrono::Local::now().format("%Y%m%d-%H%M%S")
                ));
                let _ = std::fs::copy(&path, &backup);
                *SETTINGS_ERROR.lock().unwrap() = Some(backup.display().to_string());
                log_error(format!(
                    "Настройки: файл повреждён ({error}), копия сохранена в {}",
                    backup.display()
                ));
            }
        }
    }
    json!({
            "games": [],
            "pinned": [],
            "localChannels": [],
            "minimizeToTray": true,
            "sendSpadeEvents": true,
            "autoClaim": true,
            "autoBadges": true,
            "refreshMinutes": 10,
            "priorityMode": "ending-soonest",
            "resumeMinutes": 15,
            "language": "auto",
            "streakKeeper": {
                "enabled": false,
                "dailyLimit": 5,
                "minMinutes": 9.2,
                "maxMinutes": 20,
                "delayMaxMinutes": 7,
                "excluded": [],
                "claimChests": true
            }
        })
}

fn save_settings(value: &Value) -> Result<(), String> {
    std::fs::create_dir_all(profile_dir()).ok();
    write_atomic(
        settings_path(),
        serde_json::to_string_pretty(value).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())
}

/// Сколько минут в какой день смотрели категорию — для оценки следующей цепочки.
/// Сессия «дня» GTA: стартует вручную, копит 60 минут и закрывается.
fn bump_gta_day(slug: &str, minutes: f64) {
    if slug != "grand-theft-auto-vi" && slug != "local:bratishkinoff" {
        return;
    }
    let mut settings = load_settings();
    let Some(root) = settings.as_object_mut() else { return };
    let day = root.entry("gtaDay").or_insert_with(|| json!({}));
    let Some(day) = day.as_object_mut() else { return };
    if day.get("startedAt").and_then(Value::as_str).is_none() {
        return;
    }
    if day.get("completedAt").and_then(Value::as_str).is_some() {
        return;
    }
    let watched = day.get("watched").and_then(Value::as_f64).unwrap_or(0.0) + minutes;
    day.insert("watched".into(), json!(watched.min(600.0)));
    if watched >= 60.0 {
        day.insert("completedAt".into(), json!(chrono::Utc::now().to_rfc3339()));
    }
    let _ = save_settings(&settings);
}

fn record_watch_minute(slug: &str, minutes: f64) {
    if slug.is_empty() {
        return;
    }
    let mut settings = load_settings();
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    let Some(root) = settings.as_object_mut() else { return };
    let days = root
        .entry("watchDays")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(days) = days else { return };
    let entry = days.entry(slug.to_string()).or_insert_with(|| json!({}));
    let Some(bucket) = entry.as_object_mut() else { return };
    let current = bucket.get(&date).and_then(Value::as_f64).unwrap_or(0.0);
    bucket.insert(date, json!((current + minutes).min(600.0)));
    let _ = save_settings(&settings);
}

fn settings_games() -> Vec<String> {
    load_settings()
        .get("games")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|value| text_of(Some(value))).collect())
        .unwrap_or_default()
}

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
fn farm_game(slug: String) -> Value {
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
    let _ = start_miner(None, &slug);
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
fn farm_skip() -> Value {
    log_info("Фарм: пропуск текущей игры");
    advance_game(None);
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

fn main() {
    if single_instance() {
        focus_existing_window();
        return;
    }

    // Отладка: сохранить токен через DPAPI перед запуском
    if let Some(token) = debug_env("DROPFORGE_TOKEN") {
        match save_token(token.trim()) {
            Some((login, user_id)) => println!("token saved for {login} ({user_id})"),
            None => println!("token rejected"),
        }
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_CMDS").is_ok() {
        println!("toggle: {:?}", games_toggle("escape-from-tarkov".into()).get("stats"));
        println!("toggle2: {:?}", games_toggle("albion-online".into()).get("stats"));
        println!("pin: {:?}", games_pin("albion-online".into()).get("stats"));
        println!("settings: {}", load_settings());
        println!("select_only: {:?}", games_select_only(vec!["albion-online".into()]).get("stats"));
        println!("settings after: {}", load_settings());
        return;
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_LOCAL_CHECK").is_ok() {
        let login = std::env::var("DROPFORGE_LOCAL_CHECK").unwrap_or_default();
        let snapshot = local_check_channel(login);
        let check = snapshot
            .get("settings")
            .and_then(|settings| settings.get("localCheck"))
            .cloned()
            .unwrap_or(Value::Null);
        println!("local-check: {check}");
        return;
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_DEVICE").is_ok() {
        match device_start() {
            Ok(value) => println!("device: {}", value),
            Err(error) => println!("device error: {error}"),
        }
        return;
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_CLAIM").is_ok() {
        println!("claim: {}", claim_all());
        return;
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_FARM").is_ok() {
        let list = std::env::var("DROPFORGE_FARM").unwrap_or_default();
        let games: Vec<String> = list.split(',').map(|item| item.trim().to_string()).filter(|item| !item.is_empty()).collect();
        let slug = games.first().cloned().unwrap_or_default();
        *STOPPING.lock().unwrap() = false;
        *GAMES.lock().unwrap() = games;
        *GAME_INDEX.lock().unwrap() = 0;
        let result = start_miner(None, &slug);
        println!("farm: {result}");
        std::thread::sleep(std::time::Duration::from_secs(150));
        stop_miner();
        return;
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_REFRESH").is_ok() {
        match refresh_catalog() {
            Ok(cache) => {
                let count = cache
                    .get("campaigns")
                    .and_then(Value::as_array)
                    .map(|items| items.len())
                    .unwrap_or(0);
                println!("refreshed: {count}");
            }
            Err(error) => println!("refresh error: {error}"),
        }
        return;
    }

    if cfg!(debug_assertions) && std::env::var("DROPFORGE_DUMP").is_ok() {
        let snapshot = snapshot_from_profile();
        let target = portable_root().join("snapshot.json");
        let _ = std::fs::write(&target, serde_json::to_string_pretty(&snapshot).unwrap_or_default());
        println!("{}", target.display());
        return;
    }

    tauri::Builder::default()
        .manage(MinerState { child: Mutex::new(None), pubsub: Mutex::new(None), status: Mutex::new(Value::Null) })
        .setup(|app| {
            // Поддержка: DropForge.exe --diagnostics печатает отчёт и выходит.
            if std::env::args().any(|arg| arg == "--diagnostics") {
                let report = diagnostics_report(app.handle().clone());
                if let Some(text) = report.get("text").and_then(Value::as_str) {
                    println!("{text}");
                }
                std::process::exit(0);
            }
            log_info(format!("Запуск DropForge {APP_VERSION}, профиль: {}", mask_text(&profile_dir().display().to_string())));
            #[cfg(windows)]
            if let Some(window) = app.get_webview_window("main") {
                disable_browser_accelerators(&window);
            }
            legacy_cleanup();
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let auth = read_json(auth_path()).unwrap_or(Value::Null);
                    let has_avatar = !text_of(auth.get("avatarUrl")).is_empty();
                    if has_avatar {
                        return;
                    }
                    if let Some(token) = load_token() {
                        let login = text_of(auth.get("login"));
                        if let Some(avatar) = fetch_avatar(&token, &login) {
                            store_avatar(&avatar);
                            if let Some(payload) = read_json(auth_path()) {
                                set_auth_state(payload);
                            }
                            let _ = handle.emit("state", snapshot_from_profile());
                        }
                    }
                });
            }
            // мусор от прошлых обновлений: скрипт и архив больше не нужны
            let temp = std::env::temp_dir();
            let _ = std::fs::remove_file(temp.join("dropforge-update.ps1"));
            let _ = std::fs::remove_file(temp.join("dropforge-update.zip"));
            let _ = std::fs::remove_file(temp.join("dropforge-clip.txt"));
            if let Ok(exe) = std::env::current_exe() {
                let name = exe.file_name().and_then(|value| value.to_str()).unwrap_or_default().to_string();
                if name != "DropForge.exe" {
                    if let Some(dir) = exe.parent() {
                        let duplicate = dir.join("DropForge.exe");
                        if duplicate.is_file() {
                            let _ = std::fs::remove_file(&duplicate);
                        }
                    }
                }
            }
            if std::env::var("DROPFORGE_DEVICE_UI").is_ok() {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    if let Ok(started) = device_start() {
                        *DEVICE.lock().unwrap() = json!({ "userCode": started.get("userCode"), "uri": started.get("uri") });
                        open_external(text_of(started.get("uri")));
                        let _ = handle.emit("state", snapshot_from_profile());
                    }
                });
            }
            if std::env::var("DROPFORGE_AUTOFARM").is_ok() {
                let games = settings_games();
                if let Some(slug) = games.first().cloned() {
                    *GAMES.lock().unwrap() = games;
                    *GAME_INDEX.lock().unwrap() = 0;
                    *STOPPING.lock().unwrap() = false;
                    let handle = app.handle().clone();
                    std::thread::spawn(move || {
                        let _ = start_miner(Some(handle), &slug);
                    });
                }
            }
            // автовозобновление фарма после перезапуска
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let state = read_json(farm_state_path()).unwrap_or(Value::Null);
                    if !state.get("running").and_then(Value::as_bool).unwrap_or(false) {
                        return;
                    }
                    let game = text_of(state.get("game"));
                    if game.is_empty() {
                        return;
                    }
                    let at = state
                        .get("at")
                        .and_then(Value::as_str)
                        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                        .map(|value| value.with_timezone(&chrono::Utc));
                    let elapsed = at.map(|value| (chrono::Utc::now() - value).num_seconds()).unwrap_or(i64::MAX);
                    let window_minutes = load_settings()
                        .get("resumeMinutes")
                        .and_then(Value::as_u64)
                        .unwrap_or(15);
                    if window_minutes == 0 {
                        push_log("info", "Автовозобновление выключено (окно 0 мин)".to_string());
                        save_farm_state(false, "", "");
                        return;
                    }
                    let mut resume = elapsed <= (window_minutes as i64) * 60;
                    if !resume {
                        // прошло больше 15 минут: сначала обновляем каталог
                        let _ = refresh_catalog();
                        let cache = read_json(profile_dir().join("catalog-cache.json")).unwrap_or(Value::Null);
                        let now = chrono::Utc::now();
                        resume = cache
                            .get("campaigns")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items.iter().any(|campaign| {
                                    text_of(campaign.get("game").and_then(|game| game.get("slug"))) == game
                                        && campaign_active(campaign, now)
                                })
                            })
                            .unwrap_or(false);
                    }
                    if resume {
                        // возобновляем только если у игры есть что фармить прямо
                        // сейчас: бейдж будущей кампании или уже закрытая
                        // кампания — не повод запускать вотчер
                        let now = chrono::Utc::now();
                        let snapshot = snapshot_from_profile();
                        let badge_ok = snapshot
                            .get("badges")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items.iter().any(|badge| {
                                    text_of(badge.get("gameSlug")) == game
                                        && badge.get("available").and_then(Value::as_bool).unwrap_or(false)
                                        && !badge.get("claimed").and_then(Value::as_bool).unwrap_or(false)
                                })
                            })
                            .unwrap_or(false);
                        let active_ids: std::collections::HashSet<String> = read_json(profile_dir().join("catalog-cache.json"))
                            .unwrap_or(Value::Null)
                            .get("campaigns")
                            .and_then(Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter(|campaign| {
                                        text_of(campaign.get("game").and_then(|game| game.get("slug"))) == game
                                    })
                                    .map(campaign_view)
                                    .filter(|campaign| campaign_active(campaign, now))
                                    .map(|campaign| text_of(campaign.get("id")))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let drop_ok = read_json(progress_path())
                            .unwrap_or(Value::Null)
                            .get("drops")
                            .and_then(Value::as_object)
                            .map(|drops| {
                                drops.values().any(|drop| {
                                    active_ids.contains(&text_of(drop.get("campaignId")))
                                        && !drop.get("isClaimed").and_then(Value::as_bool).unwrap_or(false)
                                        && drop.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0)
                                            < drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0)
                                })
                            })
                            .unwrap_or(false);
                        if !badge_ok && !drop_ok {
                            push_log(
                                "info",
                                "Автовозобновление: фармить нечего (кампания ещё не началась или уже закрыта) — фарм не возобновляю".to_string(),
                            );
                            save_farm_state(false, "", "");
                            return;
                        }
                    }
                    if !resume {
                        push_log("info", "Автовозобновление: кампания уже не активна — фарм не возобновляю".to_string());
                        save_farm_state(false, "", "");
                        return;
                    }
                    let queue = settings_games();
                    let mut games = queue;
                    if !games.iter().any(|slug| slug == &game) {
                        games.insert(0, game.clone());
                    }
                    let first = games.first().cloned().unwrap_or(game);
                    let channel = text_of(state.get("channel"));
                    *GAMES.lock().unwrap() = games;
                    *GAME_INDEX.lock().unwrap() = 0;
                    *STOPPING.lock().unwrap() = false;
                    let suffix = if channel.is_empty() {
                        String::new()
                    } else {
                        format!(" (канал {channel})")
                    };
                    push_log("info", format!("Автовозобновление фарма: {first}{suffix}"));
                    let _ = start_miner_on(Some(handle.clone()), &first, Some(channel.as_str()));
                    let _ = handle.emit("state", snapshot_from_profile());
                });
            }

            // подписки и серии подтягиваем фоном при каждом запуске
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    if load_token().is_none() {
                        return;
                    }
                    if let Ok(count) = refresh_follows() {
                        push_log("info", format!("Стрики: подписки загружены ({count})"));
                    }
                    let _ = handle.emit("state", snapshot_from_profile());
                });
            }

            if let Some(token) = load_token() {
                let user_id = read_json(auth_path())
                    .and_then(|value| value.get("userId").cloned())
                    .map(|value| text_of(Some(&value)))
                    .unwrap_or_default();
                start_pubsub(app.handle().clone(), &app.state::<MinerState>(), token, user_id);
                start_background(app.handle().clone());
                start_watchdog(app.handle().clone());
                start_pubsub_watchdog(app.handle().clone());
                start_tray_updater(app.handle().clone());
                start_streak_scheduler(app.handle().clone());
                start_chest_claimer(app.handle().clone());
                {
                    let _guard = STREAK_DATA.lock().unwrap();
                    close_open_sessions(None, None);
                }
                // Сессии, оборванные обновлением/падением, остаются без баланса
                // на финише — дозаполняем их в фоне, чтобы не тормозить старт.
                let backfill_handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    backfill_session_points(Some(backfill_handle));
                });
            }
            // Иконка в трее: свернуть в трей и выйти
            let show = MenuItem::with_id(app, "show", "Открыть DropForge", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &quit])?;
            let icon = app
                .default_window_icon()
                .cloned()
                .ok_or_else(|| tauri::Error::AssetNotFound("window icon".into()))?;

            let tray = TrayIconBuilder::new()
                .icon(icon)
                .tooltip("DropForge — автофарм Twitch Drops")
                .menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            app.manage(TrayHolder(Mutex::new(Some(tray))));
            Ok(())
        })
        .on_window_event(|window, event| {
            // закрытие окна сворачивает в трей, как в Electron-версии
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            settings_save,
            games_toggle,
            games_pin,
            games_select_only,
            farm_game,
            farm_clear,
            farm_skip,
            auth_login_browser,
            app_init,
            app_snapshot,
            app_snapshot_stamp,
            inventory_refresh,
            badges_refresh,
            auth_login_device,
            auth_login_token,
            auth_logout,
            local_check_channel,
            local_clear_channel,
            drops_progress,
            drops_claim_all,
            farm_start,
            farm_stop,
            app_version,
            app_language,
            app_data_dir,
            shell_open,
            diagnostics_report,
            diagnostics_open,
            logs_open,
            legacy_launch,
            report_summary,
            report_issue,
            update_check,
            update_install,
            app_quit,
            clipboard_copy_text,
            streak_snapshot,
            streak_settings_save,
            streak_refresh,
            streak_watch,
            streak_stop,
            streak_points,
            not_wired
        ])
        .build(tauri::generate_context!())
        .expect("не удалось собрать окно DropForge")
        .run(|handle, event| {
            if let tauri::RunEvent::Exit = event {
                let status = STATUS.lock().unwrap().clone();
                let running = status.get("running").and_then(Value::as_bool).unwrap_or(false);
                if running {
                    let game = text_of(status.get("game"));
                    let channel = text_of(status.get("channel").and_then(|value| value.get("login")));
                    save_farm_state(true, &game, &channel);
                }
                // убираем иконку из трея до выхода, иначе Windows показывает её до наведения
                if let Some(holder) = handle.try_state::<TrayHolder>() {
                    let _ = holder.0.lock().unwrap().take();
                }
                let miner = CHILD.lock().unwrap().take();
                let pubsub = handle
                    .try_state::<MinerState>()
                    .and_then(|state| state.pubsub.lock().unwrap().take());
                if let Some(mut child) = miner {
                    let _ = child.kill();
                }
                if let Some(mut child) = pubsub {
                    let _ = child.kill();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::{campaign_ends_at, write_atomic};
    use serde_json::json;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("dropforge-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_atomic_creates_and_replaces_without_leftovers() {
        let dir = temp_dir("replace");
        let file = dir.join("streaks.json");
        write_atomic(&file, "{\"a\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":1}");
        write_atomic(&file, "{\"a\":2,\"b\":\"кириллица\"}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":2,\"b\":\"кириллица\"}");
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "остались временные файлы: {names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_concurrent_writers_leave_valid_content() {
        let dir = temp_dir("concurrent");
        let file = dir.join("settings.json");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let file = file.clone();
                std::thread::spawn(move || {
                    for j in 0..40 {
                        let text = format!("{{\"writer\":{i},\"n\":{j},\"pad\":\"{}\"}}", "x".repeat(2000));
                        write_atomic(&file, text).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let text = std::fs::read_to_string(&file).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).expect("итоговый файл — валидный JSON");
        assert!(value.get("writer").is_some());
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_falls_back_when_target_dir_missing_reports_error() {
        let dir = temp_dir("missing").join("no-such-subdir");
        assert!(write_atomic(dir.join("x.json"), "{}").is_err());
    }

    #[test]
    fn campaign_end_accepts_both_keys_and_offsets() {
        let end = campaign_ends_at(&json!({ "endAt": "2026-11-27T12:00:00+03:00" })).unwrap();
        assert_eq!(end.to_rfc3339(), "2026-11-27T09:00:00+00:00");
        let end = campaign_ends_at(&json!({ "endsAt": "2026-11-27T09:00:00Z" })).unwrap();
        assert_eq!(end.to_rfc3339(), "2026-11-27T09:00:00+00:00");
    }

    #[test]
    fn campaign_end_ignores_missing_or_broken_dates() {
        assert!(campaign_ends_at(&json!({})).is_none());
        assert!(campaign_ends_at(&json!({ "endAt": "not-a-date" })).is_none());
        assert!(campaign_ends_at(&json!({ "endAt": null, "endsAt": "2026-11-27T09:00:00Z" })).is_some());
    }
}
