/// Значки чата Pokémon (Winter Drops Fest, 10–31 декабря 2026): покебол
/// открывается, если смотреть участвующие каналы по 20 минут в день три дня.
/// Twitch не отдаёт эту кампанию ни в каталоге, ни в инвентаре — единственный
/// источник прогресса это PubSub (drop-progress с is_sitewide), поэтому дни
/// считаем сами по событиям и храним в profile/pokemon-balls.json.
const POKEMON_FEST_FROM: &str = "2026-12-10T18:00:00Z";
const POKEMON_FEST_TO: &str = "2027-01-01T06:00:00Z";
const POKEMON_BALL_MINUTES: f64 = 20.0;
const POKEMON_BALL_DAYS: usize = 3;

fn pokemon_path() -> PathBuf {
    profile_dir().join("pokemon-balls.json")
}

fn pokemon_in_window(now: chrono::DateTime<chrono::Utc>) -> bool {
    let parse = |text: &str| chrono::DateTime::parse_from_rfc3339(text).ok().map(|at| at.with_timezone(&chrono::Utc));
    match (parse(POKEMON_FEST_FROM), parse(POKEMON_FEST_TO)) {
        (Some(from), Some(to)) => now >= from && now <= to,
        _ => false,
    }
}

/// Отмечает день в списке, если покебол досмотрен. Дни не обязательно подряд,
/// поэтому храним даты, а не счётчик: повторный досмотр в тот же день не должен
/// двигать прогресс.
fn pokemon_days_after(days: &[String], today: &str, current: f64, required: f64) -> Vec<String> {
    let mut next: Vec<String> = days.to_vec();
    if required > 0.0 && current >= required && !next.iter().any(|day| day == today) {
        next.push(today.to_string());
    }
    next
}

fn pokemon_record_ball(drop_id: &str, current: f64, required: f64) {
    if drop_id.is_empty() {
        return;
    }
    // дропы обычных кампаний считает каталог — здесь только sitewide-покеболы,
    // которых в каталоге нет
    if known_global_drop(drop_id) {
        return;
    }
    // покеболы — единственные sitewide-дропы на 20 минут; подписки и прочее
    // сюда не попадают
    if (required - POKEMON_BALL_MINUTES).abs() > 0.5 {
        return;
    }
    let now = chrono::Utc::now();
    if !pokemon_in_window(now) {
        return;
    }
    let today = now.format("%Y-%m-%d").to_string();
    let mut data = read_json(pokemon_path()).unwrap_or_else(|| json!({ "balls": [] }));
    if !data.get("balls").map(Value::is_array).unwrap_or(false) {
        data["balls"] = json!([]);
    }
    let balls = data["balls"].as_array_mut().expect("balls array");
    let index = balls.iter().position(|ball| text_of(ball.get("id")) == drop_id);
    let entry = match index {
        Some(index) => &mut balls[index],
        None => {
            balls.push(json!({
                "id": drop_id,
                "required": required,
                "current": 0.0,
                "days": [],
                "firstAt": now.to_rfc3339(),
            }));
            balls.last_mut().expect("только что добавили")
        }
    };
    let days: Vec<String> = entry
        .get("days")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| text_of(Some(item))).collect())
        .unwrap_or_default();
    let next_days = pokemon_days_after(&days, &today, current, required);
    entry["required"] = json!(required);
    entry["current"] = json!(current);
    entry["lastAt"] = json!(now.to_rfc3339());
    entry["days"] = json!(next_days);
    data["at"] = json!(now.to_rfc3339());
    if let Ok(text) = serde_json::to_string(&data) {
        let _ = write_atomic(pokemon_path(), text);
    }
}

/// Сводка для интерфейса: по каждому покеболу сколько дней уже закрыто.
fn pokemon_view() -> Value {
    let data = read_json(pokemon_path()).unwrap_or(Value::Null);
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let balls: Vec<Value> = data
        .get("balls")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|ball| {
                    let id = text_of(ball.get("id"));
                    if id.is_empty() {
                        return None;
                    }
                    let days: Vec<String> = ball
                        .get("days")
                        .and_then(Value::as_array)
                        .map(|items| items.iter().map(|item| text_of(Some(item))).collect())
                        .unwrap_or_default();
                    let required = ball.get("required").and_then(Value::as_f64).unwrap_or(POKEMON_BALL_MINUTES);
                    let current = ball.get("current").and_then(Value::as_f64).unwrap_or(0.0);
                    Some(json!({
                        "id": id,
                        "days": days.len(),
                        "daysNeeded": POKEMON_BALL_DAYS,
                        "minutes": current,
                        "required": required,
                        "today": days.iter().any(|day| *day == today),
                        "done": days.len() >= POKEMON_BALL_DAYS,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "active": pokemon_in_window(chrono::Utc::now()),
        "balls": balls,
        "daysNeeded": POKEMON_BALL_DAYS,
        "minutesPerDay": POKEMON_BALL_MINUTES,
        "until": POKEMON_FEST_TO,
    })
}
