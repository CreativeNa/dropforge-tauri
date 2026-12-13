// Модуль глобального состояния и фоновых циклов приложения.
// Подключается в `main.rs`: хранит мьютексы активных процессов/статуса, ищет sidecar-бинарники,
// запускает периодическое обновление каталога, watchdog для вотчера/PubSub и обновление тултипа трея.

/// Состояние дочерних процессов, зарегистрированное в `tauri::State`.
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
/// Ищет первый доступный бесплатный неполученный бейдж для автофарма (когда `autoFarmBadges` включён).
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
        // Автофарм для любых кампаний Pokémon (текущих и будущих) отключён.
        let slug_l = slug.to_lowercase();
        let game_l = text_of(badge.get("game")).to_lowercase();
        let campaign_l = text_of(badge.get("campaign")).to_lowercase();
        if slug_l.contains("pokemon")
            || game_l.contains("pokemon")
            || game_l.contains("pokémon")
            || campaign_l.contains("pokemon")
            || campaign_l.contains("pokémon")
        {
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
/// Проверяет, остались ли у игры неполученные бесплатные дропы за просмотр (`requiredMinutes > 0`).
fn game_has_unclaimed_watch_drops(slug: &str) -> bool {
    let snapshot = snapshot_from_profile();
    let Some(campaigns) = snapshot.get("campaigns").and_then(Value::as_array) else {
        return false;
    };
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
    for campaign in campaigns {
        if campaign.get("expired").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let cslug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        if cslug != slug {
            continue;
        }
        for drop in campaign.get("drops").and_then(Value::as_array).cloned().unwrap_or_default() {
            let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0);
            let required = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
            let current = drop.get("currentMinutes").and_then(Value::as_f64).unwrap_or(0.0);
            let claimed = drop.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
            let name = text_of(drop.get("name"));
            if let Some(req_badge) = evolution_prereq(&name) {
                if !owned.contains(req_badge) {
                    continue;
                }
            }
            if subs <= 0.0 && required > 0.0 && !claimed && current < required {
                return true;
            }
        }
    }
    false
}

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
/// Фоновый watchdog вотчера: раз в 60 с проверяет `LAST_TICK`; если тиков нет > 180 с,
/// перезапускает `watcher-svc` (не чаще 3 раз за 10 минут).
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

/// Главный фоновый цикл: периодически обновляет каталог и прогресс, останавливает фарм при завершении
/// всех дропов игры, переключает очередь и запускает автофарм бесплатных бейджей.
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
            if farm_running {
                let farm_slug = text_of(STATUS.lock().unwrap().get("game"));
                let done = if farm_slug.is_empty() || farm_slug.starts_with("local:") {
                    false
                } else if farm_queue_empty {
                    !farm_target_available(&farm_slug)
                } else {
                    !game_has_unclaimed_watch_drops(&farm_slug)
                };
                if done {
                    push_log(
                        "info",
                        format!("Фарм: в {farm_slug} награда получена — останавливаюсь"),
                    );
                    if !farm_queue_empty {
                        let mut settings = load_settings();
                        if let Some(items) = settings.get_mut("games").and_then(Value::as_array_mut) {
                            items.retain(|item| item.as_str() != Some(farm_slug.as_str()));
                            let _ = save_settings(&settings);
                        }
                    }
                    stop_miner();
                    let _ = app.emit("state", snapshot_from_profile());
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

/// Текст подсказки в трее. Дропы и стрики — разные движки, поэтому «простой»
/// показываем только когда не работает ни один из них, иначе в трее висело
/// «ничего не фармится», пока приложение смотрело канал ради баллов.
fn tray_tooltip_text(
    running: bool,
    channel: &str,
    game: &str,
    minutes: f64,
    idle_seconds: Option<u64>,
    streak: &Value,
) -> String {
    let idle_suffix = match idle_seconds {
        Some(seconds) => format!(" · проверка {seconds} с назад"),
        None => String::new(),
    };
    if running {
        return format!(
            "DropForge — фарм идёт: {} / {} · {} мин{}",
            if channel.is_empty() { "канал" } else { channel },
            if game.is_empty() { "игра" } else { game },
            minutes.round(),
            idle_suffix
        );
    }
    let login = text_of(streak.get("login"));
    if !login.is_empty() {
        let unlimited = streak.get("unlimited").and_then(Value::as_bool).unwrap_or(false);
        let watched = streak.get("minutes").and_then(Value::as_f64).unwrap_or(0.0);
        let left = if unlimited {
            "без лимита".to_string()
        } else {
            format!("на {} мин", watched.round())
        };
        return format!("DropForge — стрик: смотрю {login} · {left}");
    }
    match idle_seconds {
        Some(_) => format!("DropForge — простой{idle_suffix}"),
        None => "DropForge — простой · проверок ещё не было".to_string(),
    }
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
    let idle_seconds = LAST_TICK.lock().unwrap().map(|at| at.elapsed().as_secs());
    let streak = STREAK_ACTIVE.lock().unwrap().clone();
    let text = tray_tooltip_text(running, &channel, &game, minutes, idle_seconds, &streak);
    let short: String = text.chars().take(120).collect();
    let _ = tray.set_tooltip(Some(short.as_str()));
}

/// Фоновый поток, раз в 15 с обновляющий текст подсказки (tooltip) иконки в системном трее.
fn start_tray_updater(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        update_tray_tooltip(&app);
        std::thread::sleep(std::time::Duration::from_secs(15));
    });
}


/* ------------------------------------------------------- watch streak keeper */

