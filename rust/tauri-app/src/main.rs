#![cfg_attr(windows, windows_subsystem = "windows")]

//! Главный модуль приложения DropForge (Tauri 2).
//!
//! Инициализирует окно WebView2, иконку в трее, общие HTTP-клиенты и портативный профиль
//! (`data/profile`), подключает все подсистемы через `include!` и запускает фоновые циклы
//! (PubSub, каталог, стрики, watchdog и обновление тултипа трея).

use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::OnceLock;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager, WindowEvent};

/// Общий HTTP-клиент с пулом TCP/TLS-соединений (keep-alive).
fn shared_http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) DropForge/1.1")
            .build()
            .new_agent()
    })
}

/// Общий HTTP-клиент с браузерным User-Agent (keep-alive).
fn shared_browser_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36")
            .build()
            .new_agent()
    })
}

/// Общий HTTP-клиент для проверки и скачивания обновлений с увеличенным таймаутом.
fn shared_updater_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(180)))
            .user_agent("DropForge-Updater/1.0")
            .build()
            .new_agent()
    })
}

/// Пути и токены из окружения — только для отладочной сборки.
/// В релизе переменные игнорируются: иначе их можно использовать для подмены исполняемых файлов.
fn debug_env(name: &str) -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(name).ok()
    } else {
        None
    }
}

/// Определяет корневую папку данных: в dev-режиме учитывает `DROPFORGE_DATA`,
/// в релизе предпочитает портативную `<exe_dir>/data`, иначе `%APPDATA%/DropForge/data`.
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

/// Нормализует сырую кампанию (из глобального каталога или локальной проверки канала)
/// в единый формат, который ожидает `snapshot_from_profile` и фронтенд.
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

include!("diagnostics.rs");
include!("updater.rs");
include!("catalog.rs");
include!("auth.rs");
include!("background.rs");
include!("streaks.rs");
include!("streaks_sessions.rs");
include!("miner.rs");
include!("logging.rs");
include!("snapshot.rs");
include!("pokemon.rs");
include!("commands.rs");

fn main() {
    if single_instance() {
        focus_existing_window();
        return;
    }

    cleanup_old_logs();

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
                    if !game.starts_with("local:") && !farm_target_available(&game) {
                        push_log(
                            "info",
                            format!("Автовозобновление: в {game} все награды уже получены — фарм не возобновляю"),
                        );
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
                            let _ = window.unminimize();
                            // Windows иногда паркует свёрнутое/скрытое окно в (-32000, -32000) с размером 160x28 —
                            // восстанавливаем нормальный размер и центрируем, чтобы окно не терялось за экраном.
                            let bad_pos = window
                                .outer_position()
                                .map(|p| p.x < -10000 || p.y < -10000)
                                .unwrap_or(false);
                            let bad_size = window
                                .inner_size()
                                .map(|s| s.width < 400 || s.height < 300)
                                .unwrap_or(false);
                            if bad_size {
                                let _ = window.set_size(tauri::LogicalSize::new(1080.0, 720.0));
                            }
                            if bad_pos || bad_size {
                                let _ = window.center();
                            }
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
            if let WindowEvent::CloseRequested { api, .. } = event {
                let minimize = load_settings()
                    .get("minimizeToTray")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                push_log("info", format!("CloseRequested: minimizeToTray={minimize}"));
                if minimize {
                    api.prevent_close();
                    #[cfg(windows)]
                    if let Ok(hwnd) = window.hwnd() {
                        unsafe {
                            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                                hwnd.0 as _,
                                windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                            );
                        }
                    }
                    if let Err(err) = window.hide() {
                        push_log("warn", format!("Скрытие окна в трей не удалось: {err}"));
                    }
                } else {
                    window.app_handle().exit(0);
                }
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
    use super::{campaign_ends_at, pokemon_days_after, prune_cached_campaigns, text_of, tray_tooltip_text, write_atomic, CACHE_MAX_CAMPAIGNS};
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

    fn cached_campaign(id: &str, end: Option<String>, status: &str) -> serde_json::Value {
        let mut campaign = json!({ "id": id, "status": status });
        if let Some(end) = end {
            campaign["endAt"] = json!(end);
        }
        campaign
    }

    #[test]
    fn prune_cache_drops_expired_and_long_finished_campaigns() {
        let now = chrono::Utc::now();
        let recent = (now - chrono::Duration::hours(2)).to_rfc3339();
        let old = (now - chrono::Duration::days(4)).to_rfc3339();
        let future = (now + chrono::Duration::days(2)).to_rfc3339();
        let mut campaigns = vec![
            cached_campaign("future", Some(future.clone()), "ACTIVE"),
            cached_campaign("recent", Some(recent), "ACTIVE"),
            cached_campaign("old", Some(old), "ACTIVE"),
            cached_campaign("expired", Some(future), "EXPIRED"),
            cached_campaign("no-date", None, "ACTIVE"),
        ];

        prune_cached_campaigns(&mut campaigns);

        let ids: Vec<String> = campaigns.iter().map(|c| text_of(c.get("id"))).collect();
        assert_eq!(ids, vec!["future", "recent", "no-date"]);
    }

    #[test]
    fn prune_cache_caps_entries_keeping_latest_endings() {
        let now = chrono::Utc::now();
        let mut campaigns: Vec<serde_json::Value> = (0..CACHE_MAX_CAMPAIGNS + 5)
            .map(|index| {
                let end = (now + chrono::Duration::minutes(index as i64)).to_rfc3339();
                cached_campaign(&format!("c{index}"), Some(end), "ACTIVE")
            })
            .collect();

        prune_cached_campaigns(&mut campaigns);

        assert_eq!(campaigns.len(), CACHE_MAX_CAMPAIGNS);
        let ids: Vec<String> = campaigns.iter().map(|c| text_of(c.get("id"))).collect();
        assert!(!ids.contains(&"c0".to_string()), "самая ранняя кампания должна уйти");
        assert!(!ids.contains(&"c4".to_string()));
        assert!(ids.contains(&format!("c{}", CACHE_MAX_CAMPAIGNS + 4)));
    }

    #[test]
    fn tray_tooltip_reports_streak_instead_of_idle() {
        let streak = json!({ "login": "exigent_wires", "minutes": 0.0, "unlimited": true });
        let text = tray_tooltip_text(false, "", "", 0.0, None, &streak);
        assert_eq!(text, "DropForge — стрик: смотрю exigent_wires · без лимита");
        let streak = json!({ "login": "stintik", "minutes": 12.0, "unlimited": false });
        let text = tray_tooltip_text(false, "", "", 0.0, None, &streak);
        assert_eq!(text, "DropForge — стрик: смотрю stintik · на 12 мин");
    }

    #[test]
    fn tray_tooltip_reports_drop_farm_and_minutes() {
        let text = tray_tooltip_text(true, "exigent_wires", "Aion 2", 42.4, Some(7), &json!({}));
        assert_eq!(text, "DropForge — фарм идёт: exigent_wires / Aion 2 · 42 мин · проверка 7 с назад");
    }

    #[test]
    fn tray_tooltip_idle_does_not_claim_zero_seconds_since_check() {
        let idle = tray_tooltip_text(false, "", "", 0.0, None, &json!({}));
        assert_eq!(idle, "DropForge — простой · проверок ещё не было");
        let idle = tray_tooltip_text(false, "", "", 0.0, Some(12), &json!({}));
        assert_eq!(idle, "DropForge — простой · проверка 12 с назад");
    }

    #[test]
    fn pokemon_day_counts_once_per_day_and_only_when_fully_watched() {
        let mut days = pokemon_days_after(&[], "2026-12-11", 20.0, 20.0);
        assert_eq!(days, vec!["2026-12-11"]);

        // второй досмотр в тот же день прогресс не двигает
        days = pokemon_days_after(&days, "2026-12-11", 20.0, 20.0);
        assert_eq!(days.len(), 1);

        // недосмотр день не закрывает
        days = pokemon_days_after(&days, "2026-12-12", 4.0, 20.0);
        assert_eq!(days, vec!["2026-12-11"]);

        days = pokemon_days_after(&days, "2026-12-12", 20.0, 20.0);
        assert_eq!(days, vec!["2026-12-11", "2026-12-12"]);
    }
}
