// Модуль сборки снимка состояния (`snapshot`) для фронтенда.
// Подключается в `main.rs`: объединяет `catalog-cache.json`, `progress.json`, `settings.json`,
// статус фарма и стрики в единый JSON, вычисляя прогресс, клейм бейджей и приоритет активной кампании.

/// Возвращает текущий статус фарма или состояние простоя по умолчанию.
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

/// Собирает полный снимок состояния профиля для передачи во фронтенд через `app_snapshot` и событие `state`.
fn snapshot_from_profile() -> Value {
    let profile = profile_dir();
    let cache = read_json(profile.join("catalog-cache.json")).unwrap_or(Value::Null);
    let auth = read_json(profile.join("auth.json")).unwrap_or(Value::Null);
    let settings = read_json(profile.join("settings.json")).unwrap_or(Value::Null);

    let progress = read_json(progress_path()).unwrap_or(Value::Null);
    let minutes = progress.get("drops").cloned().unwrap_or(Value::Null);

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
                    let required = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    let benefits = drop
                        .get("benefits")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let is_badge_only = !benefits.is_empty()
                        && benefits.iter().all(|b| {
                            text_of(b.get("type")) == "BADGE"
                                || b.get("badge").and_then(Value::as_bool).unwrap_or(false)
                        });
                    let claimed_by_inventory = !benefits.is_empty()
                        && benefits.iter().all(|b| {
                            let bid = text_of(b.get("id"));
                            let bname = text_of(b.get("name"));
                            (!bid.is_empty() && claimed_ids.contains(&bid))
                                || (is_badge_only && !bname.is_empty() && owned_titles.contains(&bname))
                        });
                    let state = minutes.get(&drop_id);
                    if state.is_none() && !claimed_by_inventory {
                        continue;
                    }
                    let current = state
                        .and_then(|s| s.get("currentMinutes"))
                        .and_then(Value::as_f64)
                        .unwrap_or(if claimed_by_inventory { required } else { 0.0 });
                    let completed = required > 0.0 && current >= required;
                    // Бейджи Twitch выдаёт автоматически по достижении минут — клеймить их не нужно
                    let claimed = claimed_by_inventory
                        || state
                            .and_then(|s| s.get("isClaimed"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        || (is_badge_only && completed);
                    let display_current = if claimed && required > 0.0 {
                        required
                    } else if required > 0.0 {
                        current.min(required).max(0.0)
                    } else {
                        0.0
                    };
                    let progress_ratio = if claimed {
                        1.0
                    } else if required > 0.0 {
                        (current / required).min(1.0)
                    } else {
                        0.0
                    };
                    drop["currentMinutes"] = json!(display_current);
                    drop["remainingMinutes"] = json!(if claimed { 0.0 } else { (required - current).max(0.0) });
                    drop["progress"] = json!(progress_ratio);
                    drop["isClaimed"] = json!(claimed);
                    drop["canClaim"] = json!(!claimed && completed && !is_badge_only);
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
    let mut newest: std::collections::HashMap<String, (bool, chrono::DateTime<chrono::Utc>, String)> =
        std::collections::HashMap::new();
    for campaign in &campaigns {
        if campaign.get("expired").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
        if slug.is_empty() {
            continue;
        }
        let has_unclaimed_badge = campaign
            .get("drops")
            .and_then(Value::as_array)
            .map(|drops| {
                drops.iter().any(|drop| {
                    let claimed = drop.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
                    let minutes = drop.get("requiredMinutes").and_then(Value::as_f64).unwrap_or(0.0);
                    let subs = drop.get("requiredSubs").and_then(Value::as_f64).unwrap_or(0.0);
                    if claimed || minutes <= 0.0 || subs > 0.0 {
                        return false;
                    }
                    drop.get("benefits")
                        .and_then(Value::as_array)
                        .map(|benefits| {
                            benefits.iter().any(|b| {
                                text_of(b.get("type")) == "BADGE"
                                    || b.get("badge").and_then(Value::as_bool).unwrap_or(false)
                            })
                        })
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let start = campaign
            .get("startsAt")
            .and_then(Value::as_str)
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc))
            .unwrap_or(now);
        let id = text_of(campaign.get("id"));
        let entry = newest.entry(slug).or_insert((false, start, String::new()));
        if (has_unclaimed_badge && !entry.0) || (has_unclaimed_badge == entry.0 && start >= entry.1) {
            *entry = (has_unclaimed_badge, start, id);
        }
    }

    let campaigns: Vec<Value> = campaigns
        .into_iter()
        .map(|mut campaign| {
            let slug = text_of(campaign.get("game").and_then(|game| game.get("slug")));
            let id = text_of(campaign.get("id"));
            let is_newest = newest.get(&slug).map(|entry| entry.2 == id).unwrap_or(false);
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
                let drop_claimed = drop.get("isClaimed").and_then(Value::as_bool).unwrap_or(false);
                let claimed = drop_claimed
                    || claimed_ids.contains(&benefit_id)
                    || owned_titles.contains(&badge_name);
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
        "pokemon": pokemon_view(),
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
/// Записывает фактический прогресс (`minutes`) от Twitch (из тика вотчера или PubSub) в `progress.json`,
/// не позволяя счётчику откатываться назад в рамках того же `drop_id`.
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

/// Сохраняет состояние активного фарма в `farm-state.json` для автовозобновления после перезапуска приложения.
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

/// Читает `settings.json` и подставляет значения по умолчанию для отсутствующих ключей.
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

