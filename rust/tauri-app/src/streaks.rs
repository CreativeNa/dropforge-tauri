// Модуль управления подписками и сериями просмотров (Watch Streaks).
// Подключается в `main.rs`: хранит состояние каналов в `streaks.json`, проверяет эфиры,
// отслеживает локальные кампании каналов (с защитой от ложных и устаревших записей) и формирует данные для UI.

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

/// Выбирает случайную длительность следующей сессии стрика в заданных настройками границах,
/// избегая повторения предыдущей длительности для естественного паттерна просмотров.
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
    let cutoff = chrono::Local::now().naive_local() - chrono::Duration::hours(24);
    let mut seen = std::collections::HashSet::new();
    for line in text.lines().rev() {
        let Some(index) = line.find("[drop-progress]:") else {
            continue;
        };
        if let Some(ts) = line.get(..19) {
            if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S") {
                if dt < cutoff {
                    break;
                }
            }
        }
        let raw = line[index + "[drop-progress]:".len()..].trim();
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let data = value.get("data").cloned().unwrap_or(Value::Null);
        if data.get("is_sitewide").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let current = data.get("current_progress_min").and_then(Value::as_f64).unwrap_or(0.0);
        let required = data.get("required_progress_min").and_then(Value::as_f64).unwrap_or(0.0);
        if required > 0.0 && current >= required {
            continue;
        }
        let channel_id = text_of(data.get("channel_id"));
        if channel_id.is_empty() || !seen.insert(channel_id.clone()) {
            continue;
        }
        streak_mark_local_drop(
            &channel_id,
            &text_of(data.get("drop_id")),
            current,
            required,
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
    let agent = shared_http_agent();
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

/// Опрашивает Twitch Helix и GQL: обновляет статус эфира (`live`, `broadcastId`) и счётчики серий (`streak`) для всех подписок.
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

/// Загружает список отслеживаемых каналов пользователя через Twitch Helix `channels/followed` и сохраняет в `streaks.json`.
fn refresh_follows() -> Result<usize, String> {
    let token = load_token().ok_or("нет входа")?;
    let agent = shared_http_agent();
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
/// Проверяет, принадлежит ли `drop_id` глобальной кампании (кэш `GLOBAL_DROPS` обновляется раз в 10 мин),
/// чтобы не помечать обычные дропы как локальную кампанию канала.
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

/// Проверяет через Twitch GQL `DropsHighlightService_AvailableDrops`, действительно ли `drop_id`
/// принадлежит локальной кампании канала `channel_id` (кампания есть на канале и ограничена
/// allowlist'ом с этим каналом, а не является глобальным бейджем или общей кампанией игры).
fn channel_has_local_drop(token: &str, channel_id: &str, drop_id: &str) -> bool {
    if token.is_empty() || channel_id.is_empty() || drop_id.is_empty() {
        return false;
    }
    let campaigns = available_drops(token, channel_id);
    for campaign in campaigns {
        let has_drop = campaign
            .get("timeBasedDrops")
            .and_then(Value::as_array)
            .map(|drops| drops.iter().any(|d| text_of(d.get("id")) == drop_id))
            .unwrap_or(false);
        if !has_drop {
            continue;
        }
        let allow = campaign.get("allow").unwrap_or(&Value::Null);
        let allow_enabled = allow.get("isEnabled").and_then(Value::as_bool).unwrap_or(false);
        let in_allowlist = allow
            .get("channels")
            .and_then(Value::as_array)
            .map(|channels| {
                !channels.is_empty()
                    && channels.iter().any(|ch| text_of(ch.get("id")) == channel_id)
            })
            .unwrap_or(false);
        if allow_enabled && in_allowlist {
            return true;
        }
    }
    false
}

/// Выкидывает ложные локальные кампании, которые могли записаться раньше.
/// Разрешает кандидатов в локальные кампании: дроп сначала попадает в
/// localDropPending и становится значком только если подтверждён через
/// `DropsHighlightService_AvailableDrops` как кампания с allowlist этого канала.
fn streak_resolve_local_drops() {
    let mut events: Vec<String> = Vec::new();
    let mut to_verify: Vec<(String, String)> = Vec::new();
    {
        let _guard = STREAK_DATA.lock().unwrap();
        let mut data = load_streaks();
        let mut changed = false;
        if let Some(items) = data["channels"].as_array_mut() {
            for item in items {
                let login = text_of(item.get("login"));
                // подтверждённая запись могла оказаться глобальным дропом, завершиться или устареть
                let confirmed = item.get("localDrop").cloned().unwrap_or(Value::Null);
                if !confirmed.is_null() {
                    let drop_id = text_of(confirmed.get("dropId"));
                    let cur = confirmed.get("current").and_then(Value::as_f64).unwrap_or(0.0);
                    let req = confirmed.get("required").and_then(Value::as_f64).unwrap_or(0.0);
                    let at = chrono::DateTime::parse_from_rfc3339(&text_of(confirmed.get("at")))
                        .map(|value| value.timestamp())
                        .unwrap_or(0);
                    let expired = at > 0 && chrono::Utc::now().timestamp() - at >= 24 * 3600;
                    if known_global_drop(&drop_id) {
                        item["localDrop"] = Value::Null;
                        changed = true;
                        events.push(format!("{login} — это глобальный дроп, значок убран"));
                    } else if req > 0.0 && cur >= req {
                        item["localDrop"] = Value::Null;
                        changed = true;
                        events.push(format!("{login} — локальный дроп получен, значок убран"));
                    } else if expired {
                        item["localDrop"] = Value::Null;
                        changed = true;
                        events.push(format!("{login} — локальный дроп устарел (>24ч), значок убран"));
                    }
                }
                let pending = item.get("localDropPending").cloned().unwrap_or(Value::Null);
                if pending.is_null() {
                    continue;
                }
                let pending_drop_id = text_of(pending.get("dropId"));
                if known_global_drop(&pending_drop_id) {
                    item["localDropPending"] = Value::Null;
                    changed = true;
                    continue;
                }
                let at = chrono::DateTime::parse_from_rfc3339(&text_of(pending.get("at")))
                    .map(|value| value.timestamp())
                    .unwrap_or(0);
                if chrono::Utc::now().timestamp() - at >= 90 {
                    let channel_id = text_of(item.get("id"));
                    if !channel_id.is_empty() && !pending_drop_id.is_empty() {
                        to_verify.push((channel_id, pending_drop_id));
                    }
                }
            }
        }
        if changed {
            save_streaks(&data);
        }
    }

    // Сетевую проверку через Twitch GQL выполняем вне блокировки STREAK_DATA.
    if !to_verify.is_empty() {
        let token = load_token().unwrap_or_default();
        let mut verified: std::collections::HashMap<(String, String), bool> =
            std::collections::HashMap::new();
        for (channel_id, drop_id) in to_verify {
            let ok = channel_has_local_drop(&token, &channel_id, &drop_id);
            verified.insert((channel_id, drop_id), ok);
        }
        let _guard = STREAK_DATA.lock().unwrap();
        let mut data = load_streaks();
        let mut changed = false;
        if let Some(items) = data["channels"].as_array_mut() {
            for item in items {
                let pending = item.get("localDropPending").cloned().unwrap_or(Value::Null);
                if pending.is_null() {
                    continue;
                }
                let channel_id = text_of(item.get("id"));
                let drop_id = text_of(pending.get("dropId"));
                let Some(&is_local) = verified.get(&(channel_id, drop_id)) else {
                    continue;
                };
                let login = text_of(item.get("login"));
                if is_local {
                    events.push(format!(
                        "{login} — локальная кампания {}/{} мин",
                        pending.get("current").and_then(Value::as_f64).unwrap_or(0.0),
                        pending.get("required").and_then(Value::as_f64).unwrap_or(0.0)
                    ));
                    item["localDrop"] = pending;
                } else {
                    events.push(format!("{login} — дроп не принадлежит локальной кампании канала, пропущено"));
                }
                item["localDropPending"] = Value::Null;
                changed = true;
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

