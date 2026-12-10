// Модуль автообновления через GitHub Releases.
// Подключается в `main.rs`: проверяет новые версии и same-version хотфиксы по SHA-256 `digest`,
// скачивает архив с проверкой контрольной суммы и запускает фоновый PowerShell-скрипт подмены бинарников.

/// Кэш последнего проверенного бэкендом релиза `(url, digest)` — фронтенд не может подменить источник.
static VERIFIED_UPDATE: Mutex<Option<(String, String)>> = Mutex::new(None);

fn installed_digest_path() -> PathBuf {
    profile_dir().join("installed-digest.txt")
}

/// Определяет, вышел ли хотфикс под тем же номером версии: сравнивает `asset_digest` с `installed-digest.txt`,
/// а при его отсутствии — время обновления ассета на GitHub с mtime текущего `.exe` (+120 с запас).
fn is_hotfix_available(latest: &str, asset_digest: &str, asset_updated_at: &str) -> bool {
    if latest.is_empty() || latest != APP_VERSION || !asset_digest.starts_with("sha256:") {
        return false;
    }
    if let Ok(saved) = std::fs::read_to_string(installed_digest_path()) {
        let saved = saved.trim();
        if !saved.is_empty() {
            return saved != asset_digest.trim();
        }
    }
    let asset_ts = chrono::DateTime::parse_from_rfc3339(asset_updated_at)
        .map(|dt| dt.timestamp())
        .unwrap_or(0);
    let exe_ts = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    asset_ts > 0 && exe_ts > 0 && asset_ts > exe_ts + 120
}

/// Tauri-команда: запрашивает последний релиз на GitHub и проверяет наличие новой версии или хотфикса.
#[tauri::command]
fn update_check() -> Value {
    log_info("Обновление: проверка версии");
    let url = format!("https://api.github.com/repos/{UPDATE_REPO}/releases/latest");
    let response = match shared_updater_agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
    {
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
    let mut asset_updated_at = String::new();
    for asset in release.get("assets").and_then(Value::as_array).cloned().unwrap_or_default() {
        let name = text_of(asset.get("name"));
        let digest = text_of(asset.get("digest"));
        if name.starts_with("DropForge-") && name.ends_with("-win64.zip") && digest.starts_with("sha256:") {
            asset_url = text_of(asset.get("browser_download_url"));
            asset_name = name;
            asset_size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
            asset_digest = digest;
            asset_updated_at = text_of(asset.get("updated_at"));
            break;
        }
    }
    let hotfix = is_hotfix_available(&latest, &asset_digest, &asset_updated_at);
    let available = (!latest.is_empty() && version_greater(&latest, APP_VERSION)) || hotfix;
    let allowed_prefix = format!("https://github.com/{UPDATE_REPO}/releases/download/");
    if available && asset_url.starts_with(&allowed_prefix) && asset_digest.starts_with("sha256:") {
        *VERIFIED_UPDATE.lock().unwrap_or_else(|e| e.into_inner()) = Some((asset_url.clone(), asset_digest.clone()));
    } else {
        *VERIFIED_UPDATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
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

/// RAII-страж временной папки обновления: удаляет её при ошибке до запуска PowerShell-скрипта.
struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Tauri-команда: скачивает проверенный zip-архив, сверяет SHA-256, запускает PowerShell-обновлятор и закрывает приложение.
#[tauri::command]
fn update_install(app: tauri::AppHandle, _url: String, _digest: Option<String>) -> Value {
    // URL и контрольную сумму берём только из проверенного бэкендом релиза GitHub,
    // а не из аргументов фронтенда (защита от подмены при компрометации WebView).
    let verified = VERIFIED_UPDATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .or_else(|| {
            let _ = update_check();
            VERIFIED_UPDATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
        });
    let Some((url, raw_digest)) = verified else {
        return json!({ "started": false, "error": "нет проверенного обновления из релизов DropForge" });
    };
    log_info(format!("Обновление: установка {url}"));
    // только релизы этого репозитория: чужой zip не должен попасть в установку
    let allowed = format!("https://github.com/{UPDATE_REPO}/releases/download/");
    if !url.starts_with(&allowed) {
        return json!({ "started": false, "error": "обновления берём только из релизов DropForge" });
    }
    let expected = raw_digest.trim().to_lowercase();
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
    let mut work_guard = TempDirGuard(Some(work.clone()));
    let zip_path = work.join("update.zip");
    let script = work.join("update.ps1");
    let mut response = match shared_updater_agent().get(&url).call() {
        Ok(response) => response,
        Err(error) => return json!({ "started": false, "error": format!("скачивание: {error}") }),
    };
    let bytes = match response.body_mut().with_config().limit(64 * 1024 * 1024).read_to_vec() {
        Ok(bytes) => bytes,
        Err(error) => return json!({ "started": false, "error": format!("чтение: {error}") }),
    };
    let actual = sha256_hex(&bytes);
    if actual != expected {
        return json!({ "started": false, "error": "контрольная сумма не совпала — обновление отменено" });
    }
    let _ = std::fs::write(installed_digest_path(), raw_digest.trim());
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
        return json!({ "started": false, "error": error.to_string() });
    }
    work_guard.disarm();
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(900));
        handle.exit(0);
    });
    json!({ "started": true, "script": mask_text(&script.display().to_string()) })
}

