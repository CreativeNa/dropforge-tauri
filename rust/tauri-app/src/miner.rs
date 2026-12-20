// Модуль управления фармом дропов и PubSub-подпиской.
// Подключается в `main.rs`: запускает sidecar-процессы `dropforge-pubsub-svc` и `dropforge-watcher-svc`,
// подбирает стримы для кампании, обрабатывает тики просмотра и автоматически меняет зависшие каналы.

/// Запускает sidecar `dropforge-pubsub-svc`, передаёт токен через stdin и в фоновом потоке
/// разбирает события `drop-progress`, `stream-up`/`stream-down` и `commercial`.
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
                        let drop_id = text_of(data.get("drop_id"));
                        if let Some(cur) = data.get("current_progress_min").and_then(Value::as_f64) {
                            if !drop_id.is_empty() {
                                let slug = text_of(STATUS.lock().unwrap().get("game"));
                                if !slug.is_empty() {
                                    record_watch_progress(&slug, &drop_id, cur);
                                    let _ = handle.emit("state", snapshot_from_profile());
                                }
                            }
                        }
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
                        } else {
                            // sitewide-покеболы значков чата Pokémon: у них нет
                            // кампании в каталоге, прогресс приходит только сюда
                            pokemon_record_ball(
                                &drop_id,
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

/// Выполняет persisted GraphQL-запрос к `gql.twitch.tv/gql` от имени авторизованного пользователя.
fn gql_value(token: &str, operation: &str, hash: &str, variables: Value) -> Option<Value> {
    let agent = shared_http_agent();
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
    let agent = shared_browser_agent();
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
    let mut has_restricted = false;
    let mut has_open = false;
    for campaign in &campaigns {
        let game_slug = campaign.get("game").and_then(|game| game.get("slug")).map(|value| text_of(Some(value))).unwrap_or_default();
        if game_slug != slug {
            continue;
        }
        let restricted = campaign
            .get("allow")
            .and_then(|allow| allow.get("channels"))
            .and_then(Value::as_array)
            .map(|channels| !channels.is_empty())
            .unwrap_or(false);
        if restricted {
            has_restricted = true;
        } else {
            has_open = true;
        }
    }
    // Если у игры есть открытая кампания (как бейдж для всей категории), не блокируем фолбэк на общий каталог.
    has_restricted && !has_open
}

/// Канал из списка разрешённых, который сейчас реально в эфире И стримит именно эту игру.
fn allowed_channel_for(token: &str, slug: &str) -> Option<(String, String)> {
    let cache = read_json(profile_dir().join("catalog-cache.json"))?;
    let campaigns = cache.get("campaigns").and_then(Value::as_array)?;
    let mut candidates: Vec<(String, String)> = Vec::new();
    let mut target_game_id = String::new();
    for campaign in campaigns {
        let game_slug = campaign
            .get("game")
            .and_then(|game| game.get("slug"))
            .map(|value| text_of(Some(value)))
            .unwrap_or_default();
        if game_slug != slug {
            continue;
        }
        if target_game_id.is_empty() {
            target_game_id = campaign
                .get("game")
                .and_then(|game| game.get("id"))
                .map(|value| text_of(Some(value)))
                .unwrap_or_default();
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
    // Сначала быстро проверяем пачками по 100 через Helix /streams (1 запрос ≈ 0.3 с вместо десятков GQL).
    // Фильтруем по `game_id`, иначе попадётся стример из allowlist, который сейчас играет в другую игру.
    let client_id = auth_client_id();
    let stale: Vec<String> = STALE_CHANNELS.lock().unwrap().clone();
    for chunk in candidates.chunks(100) {
        let mut url = String::from("https://api.twitch.tv/helix/streams?first=100");
        for (id, _) in chunk {
            url.push_str("&user_id=");
            url.push_str(id);
        }
        let Ok(response) = shared_http_agent()
            .get(&url)
            .header("Client-Id", &client_id)
            .header("Authorization", &format!("Bearer {token}"))
            .call()
        else {
            break;
        };
        let Ok(body) = response.into_body().read_json::<Value>() else {
            break;
        };
        if let Some(streams) = body.get("data").and_then(Value::as_array) {
            for stream in streams {
                if !target_game_id.is_empty() && text_of(stream.get("game_id")) != target_game_id {
                    continue;
                }
                let id = text_of(stream.get("user_id"));
                let login = text_of(stream.get("user_login"));
                if !id.is_empty()
                    && !login.is_empty()
                    && !stale.iter().any(|s| s.eq_ignore_ascii_case(&login))
                {
                    return Some((id, login));
                }
            }
            continue;
        }
        break;
    }
    // Фолбэк через GQL пачками по 20, если Helix недоступен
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

static STALE_CHANNELS: std::sync::LazyLock<Mutex<Vec<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

/// Подбирает живой канал с включёнными дропами для `slug`, сортируя по числу зрителей по убыванию
/// и исключая каналы из `STALE_CHANNELS`. Возвращает `(login, channel_id)`.
fn pick_channel(token: &str, slug: &str) -> Option<(String, String)> {
    // локальная кампания канала: смотрим именно этот канал
    if let Some(login) = slug.strip_prefix("local:") {
        let id = channel_id_by_login(login)?;
        return Some((id, login.to_string()));
    }
    // Если у игры только allowlist-кампании (нет открытых кампаний на всю категорию) —
    // ищем только среди разрешённых каналов. Иначе сразу идём в каталог игры с DROPS_ENABLED.
    if has_allowed_channels(slug) {
        return allowed_channel_for(token, slug);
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
        channels.sort_by(|a, b| b.0.cmp(&a.0));
        let skipped = STALE_CHANNELS.lock().unwrap().clone();
        if let Some(found) = channels
            .iter()
            .find(|(_, _, login)| !skipped.iter().any(|s| s.eq_ignore_ascii_case(login)))
            .or_else(|| channels.first())
            .map(|(_, id, login)| (id.clone(), login.clone()))
        {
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
/// Возвращает `true`, если у игры в каталоге остались только платные дропы (`requiredSubs > 0` или `requiredMinutes <= 0`).
/// Используется как защита, чтобы бот не тратил время на кампании за подписку.
fn game_has_only_paid_drops(slug: &str) -> bool {
    if slug.is_empty() || slug.starts_with("local:") {
        return false;
    }
    let snapshot = snapshot_from_profile();
    let Some(campaigns) = snapshot.get("campaigns").and_then(Value::as_array) else {
        return false;
    };
    let mut total_drops = 0usize;
    let mut watch_drops = 0usize;
    for campaign in campaigns {
        if campaign.get("expired").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let cslug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        if cslug != slug {
            continue;
        }
        for drop in campaign.get("drops").and_then(Value::as_array).cloned().unwrap_or_default() {
            total_drops += 1;
            let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0);
            let minutes = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
            if subs <= 0.0 && minutes > 0.0 {
                watch_drops += 1;
            }
        }
    }
    total_drops > 0 && watch_drops == 0
}

/// Запускает `dropforge-watcher-svc` для игры `slug` (с приоритетом на `preferred` канал, если он в эфире)
/// и поднимает поток чтения тиков stdout с отслеживанием `STALE_CHANNELS` и обновлением `progress.json`.
fn start_miner_on(app: Option<tauri::AppHandle>, slug: &str, preferred: Option<&str>) -> Value {
    if game_has_only_paid_drops(slug) {
        let msg = "Награда платная (покупка/подписка) — фарм просмотром недоступен";
        log_info(&format!("Фарм {slug}: отклонён ({msg})"));
        return json!({ "error": msg });
    }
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
    let user_id = text_of(auth_state().get("userId"));
    let minutes = debug_env("DROPFORGE_WATCH_MINUTES").unwrap_or_else(|| "1440".to_string());
    let interval = debug_env("DROPFORGE_TICK_INTERVAL").unwrap_or_else(|| "60".to_string());
    let mut command = Command::new(&exe);
    command
        .args([
            "--channel",
            &login,
            "--channel-id",
            &channel_id,
            "--user",
            &user_id,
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
                    let mut last_minutes: Option<f64> = None;
                    let mut stale_ticks = 0usize;
                    for line in reader.lines().map_while(Result::ok) {
                        let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
                        if event.get("event").and_then(Value::as_str) != Some("tick") {
                            continue;
                        }
                        let minutes = event
                            .get("progress")
                            .and_then(|progress| progress.get("currentMinutesWatched"))
                            .and_then(Value::as_f64);
                        let spade = event.get("spadeStatus").and_then(Value::as_u64).unwrap_or(0);
                        let chunks_ok = event.get("chunksOk").and_then(Value::as_u64).unwrap_or(0);
                        let chunks_total = event.get("chunks").and_then(Value::as_u64).unwrap_or(0);
                        if ticks == 0 || spade != 204 || minutes.is_none() {
                            log_info(&format!(
                                "Тик {login_for_thread}: spade={spade}, сегменты={chunks_ok}/{chunks_total}, прогресс={}",
                                minutes.map(|m| format!("{m:.0} мин")).unwrap_or_else(|| "нет".to_string())
                            ));
                        }
                        // прогресс: обновляем минуты и отдаём снимок в UI
                        record_watch_minute(&slug_owned, 1.0);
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
                        if !is_local_campaign {
                            let progressed = match (last_minutes, minutes) {
                                (Some(prev), Some(curr)) => curr > prev,
                                (None, Some(_)) => true,
                                _ => false,
                            };
                            if progressed {
                                stale_ticks = 0;
                                last_minutes = minutes;
                            } else {
                                stale_ticks += 1;
                                if stale_ticks >= 6 {
                                    {
                                        let mut skipped = STALE_CHANNELS.lock().unwrap();
                                        if !skipped.iter().any(|s| s.eq_ignore_ascii_case(&login_for_thread)) {
                                            skipped.push(login_for_thread.clone());
                                        }
                                        if skipped.len() > 12 {
                                            skipped.remove(0);
                                        }
                                    }
                                    push_log(
                                        "warn",
                                        format!("Канал {login_for_thread} не даёт прогресса 6 тиков подряд — меняю канал"),
                                    );
                                    let _ = start_miner(handle.clone(), &slug_owned);
                                    return;
                                }
                            }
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

/// Останавливает текущий процесс `watcher-svc`, сбрасывает `STATUS` в простой и очищает `farm-state.json`.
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

