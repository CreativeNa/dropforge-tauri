// Модуль каталога кампаний и синхронизации прогресса дропов.
// Подключается в `main.rs`: загружает список кампаний (свежий источник + зеркало),
// обновляет инвентарь и полученные бейджи через Twitch GQL и сохраняет кэш в профиль.

fn http_json(url: &str) -> Option<Value> {
    let response = shared_http_agent().get(url).call().ok()?;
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
    let agent = shared_browser_agent();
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
    let agent = shared_browser_agent();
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
    let agent = shared_http_agent();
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

/// Обновляет `progress.json` (дропы в процессе, полученные награды и доступные бейджи через Twitch GQL).
/// При сетевом сбое (например, после сна ПК) сохраняет предыдущие кэшированные данные, чтобы прогресс не обнулялся.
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

    let prev = read_json(progress_path()).unwrap_or(Value::Null);
    let claimed = claimed_benefits(&token);
    let earned = earned_rewards(&token);
    let profile_badges = available_badges(&token);
    // При сетевом сбое (например, сразу после выхода ноутбука из сна) запросы возвращают
    // пустые списки — не затираем ими уже сохранённые полученные бейджи и прогресс.
    let final_drops = if drops.is_empty() && campaigns_seen == 0 {
        prev.get("drops").cloned().unwrap_or_else(|| json!({}))
    } else {
        Value::Object(drops)
    };
    let final_claimed = if claimed.is_empty() {
        prev.get("claimedBenefits").cloned().unwrap_or_else(|| json!([]))
    } else {
        json!(claimed)
    };
    let final_earned = if earned.is_empty() {
        prev.get("earnedRewards").cloned().unwrap_or_else(|| json!([]))
    } else {
        json!(earned)
    };
    let final_badges = if profile_badges.is_empty() {
        prev.get("availableBadges").cloned().unwrap_or_else(|| json!([]))
    } else {
        json!(profile_badges)
    };
    let payload = json!({
        "at": chrono::Utc::now().to_rfc3339(),
        "campaigns": campaigns_seen,
        "drops": final_drops,
        "claimedBenefits": final_claimed,
        "earnedRewards": final_earned,
        "availableBadges": final_badges,
        "watch": prev.get("watch").cloned().unwrap_or(Value::Null),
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

/// Удаляет из очереди `settings.games` игры, у которых больше нет активных кампаний в каталоге.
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

/// Сколько дней держим в кэше кампании, которые уже закончились: по ним очередь
/// понимает, что игра отработана, но вечно лежать в файле они не должны.
const CACHE_KEEP_ENDED_DAYS: i64 = 3;
/// Потолок числа кампаний в кэше — страховка от разрастания catalog-cache.json.
const CACHE_MAX_CAMPAIGNS: usize = 400;

/// Чистит кэш каталога от старых кампаний: помеченные EXPIRED и те, что
/// закончились больше трёх дней назад. Свежие завершённые остаются — иначе
/// очередь потеряет доказательство, что игра отработана.
/// Очищает `catalog-cache.json` от давно завершившихся кампаний и ограничивает размер кэша.
fn prune_cached_campaigns(campaigns: &mut Vec<Value>) {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(CACHE_KEEP_ENDED_DAYS);
    campaigns.retain(|campaign| {
        if campaign.get("status").and_then(Value::as_str) == Some("EXPIRED") {
            return false;
        }
        // без даты окончания считаем кампанию живой: доказать обратное нельзя
        campaign_ends_at(campaign)
            .map(|end| end >= cutoff)
            .unwrap_or(true)
    });
    if campaigns.len() <= CACHE_MAX_CAMPAIGNS {
        return;
    }
    // оставляем то, что закончится позже: активная работа важнее истории
    let mut order: Vec<usize> = (0..campaigns.len()).collect();
    order.sort_by_key(|index| {
        campaign_ends_at(&campaigns[*index])
            .map(|end| end.timestamp())
            .unwrap_or(i64::MAX)
    });
    let mut stale: Vec<usize> = order
        .into_iter()
        .take(campaigns.len() - CACHE_MAX_CAMPAIGNS)
        .collect();
    stale.sort_unstable();
    for index in stale.into_iter().rev() {
        campaigns.remove(index);
    }
}

/// Полностью обновляет каталог кампаний: пробует свежий источник (`dropsalerts.com`), при отказе —
/// GitHub-зеркало, добавляет reward-кампании и локальные дропы, затем сохраняет `catalog-cache.json`.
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
    // а из самого кэша убираем всё, что закончилось давно: очередь уже отработала
    let before = campaigns.len();
    prune_cached_campaigns(&mut campaigns);
    if campaigns.len() != before {
        log_info(format!(
            "Кэш каталога: убрано {} старых кампаний",
            before - campaigns.len()
        ));
    }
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

