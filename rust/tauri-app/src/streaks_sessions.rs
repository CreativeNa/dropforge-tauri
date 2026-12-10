// Модуль планировщика и выполнения сессий Watch Streaks.
// Подключается в `main.rs`: запускает короткие просмотры для продления серий через `watcher-svc`,
// автоматически собирает бонусные сундуки баллов канала и дозаполняет баланс оборванных сессий.

/// Завершает открытую сессию просмотра стрика для `login`: запрашивает итоговый баланс баллов
/// вне блокировки `STREAK_DATA`, считает дельту и обновляет запись в `streaks.json`.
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
/// Дозаполняет `pointsAfter` у незакрытых/оборванных сессий после перезапуска или падения приложения.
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
    let agent = shared_http_agent();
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

/// Фоновый поток: пока идёт просмотр стрика, периодически проверяет и забирает бонусные сундуки баллов канала.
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

/// Запускает сессию просмотра стрика через `watcher-svc --points-only` на `seconds` секунд
/// (или без лимита при `seconds == 0`), фиксирует стартовый баланс баллов и таймер автозавершения.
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

/// Фоновый планировщик Watch Streaks: периодически проверяет эфиры, очищает устаревшие локальные дропы
/// и автоматически запускает просмотр следующего подходящего канала в эфире.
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

