use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::AppHandle;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const SILENT_ARGS: [&str; 3] = ["/S", "/R", "/UPDATE"];
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

static INSTALLING: AtomicBool = AtomicBool::new(false);

pub const UPDATE_FEED_URL: &str = "http://111.230.247.111/closedport/latest.json";

#[derive(Deserialize)]
struct UpdateManifest {
    version: String,
    #[serde(default)]
    notes: String,
    url: String,
    #[serde(default)]
    sha256: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub notes: String,
    pub url: String,
    pub available: bool,
}

pub fn current_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

pub fn check_update() -> Result<UpdateInfo, String> {
    let manifest = fetch_manifest()?;
    Ok(UpdateInfo {
        current: current_version(),
        latest: manifest.version.clone(),
        notes: manifest.notes,
        url: manifest.url,
        available: is_newer(&manifest.version, &current_version()),
    })
}

pub fn install_update(app: AppHandle) -> Result<String, String> {
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return Err("更新正在进行中".to_string());
    }
    let result = prepare_and_launch();
    match &result {
        Ok(_) => {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                app.exit(0);
            });
        }
        Err(_) => INSTALLING.store(false, Ordering::SeqCst),
    }
    result
}

fn prepare_and_launch() -> Result<String, String> {
    let manifest = fetch_manifest()?;
    if !is_newer(&manifest.version, &current_version()) {
        return Err("当前已是最新版本".to_string());
    }
    if manifest.url.trim().is_empty() {
        return Err("更新清单没有安装包地址".to_string());
    }
    let package = download_installer(&manifest)?;
    launch_silent(&package)?;
    Ok(format!(
        "正在静默安装 {}，完成后会自动重新打开",
        manifest.version
    ))
}

fn fetch_manifest() -> Result<UpdateManifest, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let mut response = agent
        .get(UPDATE_FEED_URL)
        .call()
        .map_err(|e| format!("无法连接更新服务器：{e}"))?;
    let status = u16::from(response.status());
    if !(200..300).contains(&status) {
        return Err(format!("更新服务器返回 {status}"));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("无法读取更新清单：{e}"))?;
    if content_type.contains("text/html") || body.trim_start().starts_with("<!DOCTYPE html") {
        return Err(format!(
            "更新服务器返回了网页而不是 JSON，请配置 /closedport/ 静态目录：{UPDATE_FEED_URL}"
        ));
    }
    serde_json::from_str::<UpdateManifest>(&body).map_err(|e| {
        let preview: String = body.chars().take(120).collect();
        format!("更新清单 JSON 格式错误：{e}；响应开头：{preview}")
    })
}

fn download_installer(manifest: &UpdateManifest) -> Result<PathBuf, String> {
    if !manifest.url.to_ascii_lowercase().ends_with(".exe") {
        return Err("静默更新只支持 NSIS 安装包（*-setup.exe）".to_string());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(180)))
        .build()
        .into();
    let mut response = agent
        .get(&manifest.url)
        .call()
        .map_err(|e| format!("下载安装包失败：{e}"))?;
    let status = u16::from(response.status());
    if !(200..300).contains(&status) {
        return Err(format!("下载安装包失败，状态码 {status}"));
    }
    let bytes = response
        .body_mut()
        .read_to_vec()
        .map_err(|e| format!("读取安装包失败：{e}"))?;
    if bytes.len() < 64 {
        return Err("安装包内容为空".to_string());
    }
    if !manifest.sha256.trim().is_empty() {
        let actual = hex_lower(&Sha256::digest(&bytes));
        if actual != manifest.sha256.trim().to_ascii_lowercase() {
            return Err("安装包校验失败，请重新发布更新".to_string());
        }
    }
    let path = std::env::temp_dir().join(format!("closedport-setup-{}.exe", manifest.version));
    let mut file = File::create(&path).map_err(|e| format!("无法保存安装包：{e}"))?;
    file.write_all(&bytes)
        .map_err(|e| format!("写入安装包失败：{e}"))?;
    Ok(path)
}

/// `/S` 静默，`/R` 装完重新打开，`/UPDATE` 按更新覆盖、不进安装向导。
#[cfg(windows)]
fn launch_silent(package: &Path) -> Result<(), String> {
    Command::new(package)
        .args(SILENT_ARGS)
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("无法启动安装程序：{e}，可手动运行：{}", package.display()))
}

#[cfg(not(windows))]
fn launch_silent(package: &Path) -> Result<(), String> {
    Err(format!(
        "当前平台不支持自动安装，请手动运行：{}",
        package.display()
    ))
}

fn is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

fn parse_version(value: &str) -> [u32; 3] {
    let mut parts = value
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|item| !item.is_empty())
        .filter_map(|item| item.parse::<u32>().ok());
    [
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    ]
}

fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
