// Модуль авторизации Twitch и безопасного хранения OAuth-токена.
// Подключается в `main.rs`: реализует вход через Device Code, браузер и ручной токен,
// а на Windows шифрует токен в `tauri-auth.json` с помощью DPAPI (`CryptProtectData`).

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

/// Шифрует (`protect = true`) или расшифровывает данные через Windows DPAPI в контексте текущего пользователя.
/// Выходной буфер выделяется Windows и обязан освобождаться через `LocalFree`.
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

/// Проверяет OAuth-токен через `/oauth2/validate` и возвращает `(login, user_id, client_id)`.
fn validate_token(token: &str) -> Option<(String, String, String)> {
    let agent = shared_http_agent();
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
    let agent = shared_http_agent();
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

/// Валидирует токен, шифрует его через DPAPI (`enc:<base64>`), атомарно сохраняет в `tauri-auth.json`,
/// подтягивает аватарку и обновляет кэш `AUTH_CACHE`.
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

/// Читает и расшифровывает OAuth-токен из `tauri-auth.json` (ожидает префикс `enc:`).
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
    let agent = shared_http_agent();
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

/// Запрашивает список активных кампаний в процессе (`dropCampaignsInProgress`) через Twitch GQL `Inventory`.
fn inventory_campaigns(token: &str) -> Vec<Value> {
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
        .and_then(|inventory| inventory.get("dropCampaignsInProgress"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

use std::process::{Child, Command};
use std::sync::Mutex;

