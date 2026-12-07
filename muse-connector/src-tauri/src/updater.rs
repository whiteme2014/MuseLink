//! 应用内自动更新与同步更新日志模块。
//!
//! 安全与行为约束：
//! - 正式构建直接使用 `tauri.conf.json` 中编译期固化的 Minisign 公钥与 HTTPS 端点，
//!   不接受运行时环境变量覆盖，防止环境污染劫持更新来源。
//! - 仅 Windows NSIS 安装版支持应用内被动静默安装与自动重启（`/P /UPDATE /R`）；
//!   便携版 ZIP、Linux 与开发模式仅支持版本检查与更新日志同步，由用户按需前往 Releases 下载。
//! - 下载与签名校验期间保持现有连接不断流；校验通过后先停止隧道、本地 API、命令执行与
//!   托管 Everything 索引进程，再拉起安装器；若安装器拉起失败则自动尝试恢复服务。

use crate::core::audit::Audit;
use crate::profile::{Language, RuntimeProfile};
use crate::service::ServiceController;
use serde::Serialize;
use std::collections::HashMap;
#[cfg(any(target_os = "windows", target_os = "linux", test))]
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_updater::{Error as UpdaterError, Update, UpdaterExt};

pub const RELEASES_PAGE_URL: &str = "https://github.com/Aenvo/MuseLink/releases/latest";
const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/Aenvo/MuseLink/releases/latest/download/latest.json";
const CHANGELOG_RAW_ZH_URL: &str =
    "https://raw.githubusercontent.com/Aenvo/MuseLink/main/CHANGELOG.md";
const CHANGELOG_RAW_EN_URL: &str =
    "https://raw.githubusercontent.com/Aenvo/MuseLink/main/CHANGELOG.en.md";
const CHANGELOG_RAW_JA_URL: &str =
    "https://raw.githubusercontent.com/Aenvo/MuseLink/main/CHANGELOG.ja.md";
const CHANGELOG_RAW_KO_URL: &str =
    "https://raw.githubusercontent.com/Aenvo/MuseLink/main/CHANGELOG.ko.md";
const CHANGELOG_WEB_ZH_URL: &str = "https://github.com/Aenvo/MuseLink/blob/main/CHANGELOG.md";
const CHANGELOG_WEB_EN_URL: &str = "https://github.com/Aenvo/MuseLink/blob/main/CHANGELOG.en.md";
const CHANGELOG_WEB_JA_URL: &str = "https://github.com/Aenvo/MuseLink/blob/main/CHANGELOG.ja.md";
const CHANGELOG_WEB_KO_URL: &str = "https://github.com/Aenvo/MuseLink/blob/main/CHANGELOG.ko.md";

const BUNDLED_CHANGELOG_ZH: &str = include_str!("../../../CHANGELOG.md");
const BUNDLED_CHANGELOG_EN: &str = include_str!("../../../CHANGELOG.en.md");
const BUNDLED_CHANGELOG_JA: &str = include_str!("../../../CHANGELOG.ja.md");
const BUNDLED_CHANGELOG_KO: &str = include_str!("../../../CHANGELOG.ko.md");

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const CHANGELOG_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CHANGELOG_BYTES: usize = 512 * 1024;
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const PROGRESS_EMIT_STEP_BYTES: u64 = 64 * 1024;
const PROGRESS_EVENT: &str = "update-progress";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum InstallKind {
    Nsis,
    AppImage,
    Portable,
    Linux,
    Development,
    Unsupported,
}

impl InstallKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nsis => "nsis",
            Self::AppImage => "appimage",
            Self::Portable => "portable",
            Self::Linux => "linux",
            Self::Development => "development",
            Self::Unsupported => "unsupported",
        }
    }

    pub fn can_install_in_app(self) -> bool {
        matches!(self, Self::Nsis | Self::AppImage)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateCheckResult {
    pub configured: bool,
    pub available: bool,
    pub current_version: String,
    pub version: Option<String>,
    pub notes: Option<String>,
    pub date: Option<String>,
    pub can_install_in_app: bool,
    pub install_kind: String,
    pub releases_url: String,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateProgress {
    pub stage: String,
    pub downloaded: u64,
    pub total: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangelogResponse {
    pub markdown: String,
    pub source: String,
    pub synced_at: Option<String>,
    pub remote_url: String,
}

#[derive(Debug, Clone)]
struct CachedChangelog {
    markdown: String,
    synced_at: String,
}

#[derive(Default)]
pub struct UpdaterRuntime {
    pending: Mutex<Option<Update>>,
    changelogs: Mutex<HashMap<&'static str, CachedChangelog>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DebugOverride {
    endpoint: String,
    pubkey: Option<String>,
}

fn debug_install_qa_enabled() -> bool {
    #[cfg(debug_assertions)]
    {
        std::env::var("MUSE_CONNECTOR_UPDATE_QA").ok().as_deref() == Some("1")
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

pub fn install_kind(profile: &RuntimeProfile) -> InstallKind {
    if profile.is_development() {
        if cfg!(target_os = "windows") && debug_install_qa_enabled() {
            return InstallKind::Nsis;
        }
        return InstallKind::Development;
    }
    #[cfg(target_os = "windows")]
    {
        let installed = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(has_nsis_uninstaller))
            .unwrap_or(false);
        if installed {
            InstallKind::Nsis
        } else {
            InstallKind::Portable
        }
    }
    #[cfg(target_os = "linux")]
    {
        let running_appimage = std::env::var_os("APPIMAGE")
            .is_some_and(|path| !path.is_empty() && Path::new(&path).is_file());
        if running_appimage {
            InstallKind::AppImage
        } else {
            InstallKind::Linux
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        InstallKind::Unsupported
    }
}

#[cfg(any(target_os = "windows", test))]
fn has_nsis_uninstaller(install_dir: &Path) -> bool {
    install_dir.join("uninstall.exe").is_file()
}

pub fn is_configured() -> bool {
    // 本 fork 为自维护版本：应用内更新已彻底关闭，不再连接官方更新服务器。
    false
}

pub fn debug_auto_check_enabled() -> bool {
    #[cfg(debug_assertions)]
    {
        debug_override().is_some() || debug_install_qa_enabled()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

#[cfg(any(debug_assertions, test))]
fn is_loopback_http(parsed: &reqwest::Url) -> bool {
    parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
}

#[cfg(any(debug_assertions, test))]
fn parse_debug_override(endpoint: String, key: Option<String>) -> Option<DebugOverride> {
    let pubkey = match key {
        Some(value) if value.trim().is_empty() => return None,
        Some(value) => Some(value),
        None => None,
    };
    let parsed = reqwest::Url::parse(&endpoint).ok()?;
    let scheme_ok = parsed.scheme() == "https" || is_loopback_http(&parsed);
    if !scheme_ok || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(DebugOverride { endpoint, pubkey })
}

fn debug_override() -> Option<DebugOverride> {
    #[cfg(debug_assertions)]
    {
        let endpoint = std::env::var("MUSE_CONNECTOR_UPDATE_ENDPOINT").ok()?;
        let key = std::env::var("MUSE_CONNECTOR_UPDATE_PUBLIC_KEY").ok();
        parse_debug_override(endpoint, key)
    }
    #[cfg(not(debug_assertions))]
    {
        None
    }
}

fn build_updater(app: &AppHandle) -> Result<tauri_plugin_updater::Updater, String> {
    let mut builder = app.updater_builder().timeout(CHECK_TIMEOUT);
    if let Some(override_cfg) = debug_override() {
        let parsed = override_cfg
            .endpoint
            .parse()
            .map_err(|_| "更新源地址无效".to_string())?;
        if let Some(pubkey) = override_cfg.pubkey {
            builder = builder.pubkey(pubkey);
        }
        builder = builder
            .endpoints(vec![parsed])
            .map_err(|_| "更新源必须使用 HTTPS".to_string())?;
    }
    builder
        .build()
        .map_err(|_| "更新配置无效，请稍后重试".to_string())
}

fn check_error_message(error: &UpdaterError) -> String {
    match error {
        UpdaterError::Reqwest(_) | UpdaterError::Network(_) => {
            "更新检查失败，请检查网络连接后重试".into()
        }
        _ => "更新检查暂时不可用，请稍后重试".into(),
    }
}

fn install_error_message(error: &UpdaterError) -> String {
    match error {
        UpdaterError::Minisign(_) => "更新包签名校验失败，已停止安装；当前连接保持原状态".into(),
        UpdaterError::Reqwest(_) | UpdaterError::Network(_) => {
            "更新下载失败，请检查网络后重试；当前连接保持原状态".into()
        }
        _ => "更新下载或校验失败，当前连接保持原状态".into(),
    }
}

fn changelog_urls(language: Language) -> (&'static str, &'static str, &'static str, &'static str) {
    match language {
        Language::Chinese => (
            "zh-CN",
            BUNDLED_CHANGELOG_ZH,
            CHANGELOG_RAW_ZH_URL,
            CHANGELOG_WEB_ZH_URL,
        ),
        Language::English => (
            "en",
            BUNDLED_CHANGELOG_EN,
            CHANGELOG_RAW_EN_URL,
            CHANGELOG_WEB_EN_URL,
        ),
        Language::Japanese => (
            "ja",
            BUNDLED_CHANGELOG_JA,
            CHANGELOG_RAW_JA_URL,
            CHANGELOG_WEB_JA_URL,
        ),
        Language::Korean => (
            "ko",
            BUNDLED_CHANGELOG_KO,
            CHANGELOG_RAW_KO_URL,
            CHANGELOG_WEB_KO_URL,
        ),
    }
}

fn bundled_changelog_response(language: Language) -> ChangelogResponse {
    let (_, bundled, _, web_url) = changelog_urls(language);
    ChangelogResponse {
        markdown: bundled.to_owned(),
        source: "bundled".into(),
        synced_at: None,
        remote_url: web_url.into(),
    }
}

#[tauri::command]
pub fn get_bundled_changelog(
    language: Language,
    _runtime: State<'_, UpdaterRuntime>,
) -> ChangelogResponse {
    bundled_changelog_response(language)
}

#[tauri::command]
pub async fn fetch_remote_changelog(
    language: Language,
    _runtime: State<'_, UpdaterRuntime>,
) -> Result<ChangelogResponse, String> {
    // 应用内更新已彻底关闭：更新日志只使用随应用内置的版本，不再远程同步。
    Ok(bundled_changelog_response(language))
}

#[derive(Debug, serde::Deserialize)]
struct StaticReleaseManifest {
    version: String,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    pub_date: Option<String>,
}

fn parse_semver_triple(version: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    let (core, is_prerelease) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let core = core.split_once('+').map_or(core, |(c, _)| c);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, is_prerelease))
}

fn is_newer_version(current: &str, remote: &str) -> bool {
    let (Some((cmaj, cmin, cpat, cpre)), Some((rmaj, rmin, rpat, rpre))) =
        (parse_semver_triple(current), parse_semver_triple(remote))
    else {
        return false;
    };
    match (rmaj, rmin, rpat).cmp(&(cmaj, cmin, cpat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        // 同主次修订号时，正式版高于预发布版
        std::cmp::Ordering::Equal => cpre && !rpre,
    }
}

async fn check_static_manifest(
    current_version: String,
    kind: InstallKind,
    logs: &Audit,
) -> Result<UpdateCheckResult, String> {
    let endpoint = debug_override()
        .map(|cfg| cfg.endpoint)
        .unwrap_or_else(|| DEFAULT_MANIFEST_URL.to_owned());
    check_static_manifest_from_endpoint(&endpoint, current_version, kind, logs).await
}

async fn check_static_manifest_from_endpoint(
    endpoint: &str,
    current_version: String,
    kind: InstallKind,
    logs: &Audit,
) -> Result<UpdateCheckResult, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut client_builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            let url = attempt.url();
            let allowed = url.scheme() == "https"
                || cfg!(debug_assertions)
                    && url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
            if allowed {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .timeout(CHECK_TIMEOUT)
        .user_agent(concat!("MuseLink/", env!("CARGO_PKG_VERSION")));
    #[cfg(any(debug_assertions, test))]
    if reqwest::Url::parse(endpoint)
        .ok()
        .is_some_and(|url| is_loopback_http(&url))
    {
        // 开发/测试本地回环 Mock 不走系统代理，避免被本机 HTTP 代理拦截返回 502。
        client_builder = client_builder.no_proxy();
    }
    let client = client_builder
        .build()
        .map_err(|_| "更新检查暂时不可用，请稍后重试".to_string())?;
    let mut response = client.get(endpoint).send().await.map_err(|error| {
        logs.runtime_entry("warn", &format!("更新检查失败：{error}"));
        "更新检查失败，请检查网络连接后重试".to_string()
    })?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        logs.runtime_entry("info", "更新源尚无可用更新清单，按已是最新版本处理");
        return Ok(UpdateCheckResult {
            configured: true,
            available: false,
            current_version,
            version: None,
            notes: None,
            date: None,
            can_install_in_app: false,
            install_kind: kind.as_str().into(),
            releases_url: RELEASES_PAGE_URL.into(),
            message: Some("当前已是最新版本".into()),
        });
    }
    if response.status() != reqwest::StatusCode::OK {
        logs.runtime_entry(
            "warn",
            &format!("更新检查返回异常状态码：{}", response.status()),
        );
        return Err("更新检查暂时不可用，请稍后重试".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        logs.runtime_entry("warn", &format!("更新清单读取中断：{error}"));
        "更新检查失败，请检查网络连接后重试".to_string()
    })? {
        if bytes.len() + chunk.len() > MAX_MANIFEST_BYTES {
            logs.runtime_entry("warn", "更新清单响应超出允许大小");
            return Err("更新检查暂时不可用，请稍后重试".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let manifest: StaticReleaseManifest = serde_json::from_slice(&bytes).map_err(|error| {
        logs.runtime_entry("warn", &format!("更新清单解析失败：{error}"));
        "更新检查暂时不可用，请稍后重试".to_string()
    })?;
    let remote_version = manifest
        .version
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();
    if is_newer_version(&current_version, &remote_version) {
        logs.runtime_entry("info", &format!("发现新版本 v{remote_version}"));
        Ok(UpdateCheckResult {
            configured: true,
            available: true,
            current_version,
            version: Some(remote_version),
            notes: manifest.notes,
            date: manifest.pub_date,
            can_install_in_app: false,
            install_kind: kind.as_str().into(),
            releases_url: RELEASES_PAGE_URL.into(),
            message: None,
        })
    } else {
        Ok(UpdateCheckResult {
            configured: true,
            available: false,
            current_version,
            version: None,
            notes: None,
            date: None,
            can_install_in_app: false,
            install_kind: kind.as_str().into(),
            releases_url: RELEASES_PAGE_URL.into(),
            message: Some("当前已是最新版本".into()),
        })
    }
}

#[tauri::command]
pub async fn check_updates(
    app: AppHandle,
    state: State<'_, Arc<ServiceController>>,
    runtime: State<'_, UpdaterRuntime>,
) -> Result<UpdateCheckResult, String> {
    // 本 fork 为自维护版本：应用内更新已彻底关闭，检查直接返回未配置结果，
    // 不再向官方更新服务器发出任何请求。
    if let Ok(mut pending) = runtime.pending.lock() {
        *pending = None;
    }
    let kind = install_kind(&state.profile);
    Ok(UpdateCheckResult {
        configured: false,
        available: false,
        current_version: app.package_info().version.to_string(),
        version: None,
        notes: None,
        date: None,
        can_install_in_app: false,
        install_kind: kind.as_str().into(),
        releases_url: RELEASES_PAGE_URL.into(),
        message: Some("应用内更新未配置".into()),
    })
}

#[tauri::command]
pub async fn install_update(
    _app: AppHandle,
    _state: State<'_, Arc<ServiceController>>,
    runtime: State<'_, UpdaterRuntime>,
) -> Result<(), String> {
    // 应用内更新已彻底关闭：清掉可能残留的待安装更新并直接拒绝。
    if let Ok(mut pending) = runtime.pending.lock() {
        *pending = None;
    }
    Err("应用内更新未配置".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn debug_override_and_release_metadata_fail_closed() {
        assert!(
            parse_debug_override("http://example.com/update".into(), Some("key".into())).is_none()
        );
        assert!(parse_debug_override("http://127.0.0.1:18899/latest.json".into(), None).is_some());
        assert!(
            parse_debug_override(
                "https://user:secret@example.com/update".into(),
                Some("key".into())
            )
            .is_none()
        );
        assert!(
            parse_debug_override("https://example.com/update".into(), Some(" ".into())).is_none()
        );
        assert!(
            parse_debug_override("https://example.com/update".into(), Some("key".into())).is_some()
        );

        let valid = json!({
            "version": "v0.2.2",
            "platforms": {
                "windows-x86_64": {
                    "url": "https://github.com/Aenvo/MuseLink/releases/download/v0.2.2/MuseLink-0.2.2-windows-x64-setup.exe",
                    "signature": "disposable-invalid-signature"
                }
            }
        });
        let parsed: tauri_plugin_updater::RemoteRelease = serde_json::from_value(valid).unwrap();
        assert_eq!(parsed.version.to_string(), "0.2.2");
        assert!(parsed.download_url("windows-aarch64").is_err());
        assert!(
            serde_json::from_value::<tauri_plugin_updater::RemoteRelease>(
                json!({"version": "invalid"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<tauri_plugin_updater::RemoteRelease>(
                json!({"version": "0.2.2", "url": "https://example.com/update.exe"})
            )
            .is_err()
        );
    }

    #[test]
    fn bundled_changelogs_are_embedded_and_non_empty() {
        assert!(BUNDLED_CHANGELOG_ZH.contains("## [v0.2."));
        assert!(BUNDLED_CHANGELOG_EN.contains("## [v0.2."));
        assert!(BUNDLED_CHANGELOG_JA.contains("## [v0.2."));
        assert!(BUNDLED_CHANGELOG_KO.contains("## [v0.2."));
        assert_eq!(
            changelog_urls(Language::Japanese),
            (
                "ja",
                BUNDLED_CHANGELOG_JA,
                CHANGELOG_RAW_JA_URL,
                CHANGELOG_WEB_JA_URL,
            )
        );
        assert_eq!(
            changelog_urls(Language::Korean),
            (
                "ko",
                BUNDLED_CHANGELOG_KO,
                CHANGELOG_RAW_KO_URL,
                CHANGELOG_WEB_KO_URL,
            )
        );
    }

    #[test]
    fn nsis_uninstaller_detection_distinguishes_installed_and_portable() {
        let dir = std::env::temp_dir().join(format!(
            "muselink-updater-kind-{}",
            crate::core::token::generate()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!has_nsis_uninstaller(&dir));
        std::fs::write(dir.join("uninstall.exe"), b"stub").unwrap();
        assert!(has_nsis_uninstaller(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn semver_comparison_handles_v_prefix_and_prereleases() {
        assert!(is_newer_version("0.2.2", "0.2.3"));
        assert!(is_newer_version("0.2.2", "v0.3.0"));
        assert!(is_newer_version("0.2.3-rc.1", "0.2.3"));
        assert!(!is_newer_version("0.2.3", "0.2.3"));
        assert!(!is_newer_version("0.2.3", "0.2.2"));
        assert!(!is_newer_version("0.2.3", "0.2.3-rc.1"));
        assert!(!is_newer_version("0.2.3", "invalid"));
    }

    #[tokio::test]
    async fn static_manifest_check_handles_new_version_404_and_logs_failures() {
        use axum::{Router, http::StatusCode, routing::get};

        let app = Router::new()
            .route(
                "/newer.json",
                get(|| async {
                    (
                        StatusCode::OK,
                        r#"{"version":"v9.9.9","pub_date":"2026-11-28T00:00:00Z","notes":"release notes"}"#,
                    )
                }),
            )
            .route("/missing.json", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/unavailable.json",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route(
                "/corrupt.json",
                get(|| async { (StatusCode::OK, "{not-valid-json") }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!(
            "muselink-updater-manifest-{}",
            crate::core::token::generate()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("server.log");
        let logs = Audit::runtime(log_path.clone());

        let newer = check_static_manifest_from_endpoint(
            &format!("http://{addr}/newer.json"),
            "0.3.1".into(),
            InstallKind::Unsupported,
            &logs,
        )
        .await
        .unwrap();
        assert!(newer.available);
        assert_eq!(newer.version.as_deref(), Some("9.9.9"));
        assert!(!newer.can_install_in_app);

        let missing = check_static_manifest_from_endpoint(
            &format!("http://{addr}/missing.json"),
            "0.3.1".into(),
            InstallKind::Unsupported,
            &logs,
        )
        .await
        .unwrap();
        assert!(!missing.available);

        let err_503 = check_static_manifest_from_endpoint(
            &format!("http://{addr}/unavailable.json"),
            "0.3.1".into(),
            InstallKind::Unsupported,
            &logs,
        )
        .await
        .unwrap_err();
        assert!(err_503.contains("暂时不可用"));

        let err_json = check_static_manifest_from_endpoint(
            &format!("http://{addr}/corrupt.json"),
            "0.3.1".into(),
            InstallKind::Unsupported,
            &logs,
        )
        .await
        .unwrap_err();
        assert!(err_json.contains("暂时不可用"));

        let written = std::fs::read_to_string(&log_path).unwrap();
        assert!(written.contains("发现新版本 v9.9.9"));
        assert!(written.contains("更新检查返回异常状态码：503"));
        assert!(written.contains("更新清单解析失败："));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
