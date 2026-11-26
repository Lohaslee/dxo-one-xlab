//! 客户端更新：Gitee Releases 托管的 Tauri v2 更新（检查 / 下载安装 / 重启）。
//!
//! 更新是显式用户动作：检查只读、失败如实回报；安装失败一律把原因抛给前端，
//! 不静默——否则用户会误以为「已是最新」。

use serde::Serialize;
use tauri::Emitter;
use tauri_plugin_updater::UpdaterExt;

/// 当前机器在 `latest.json` 里对应的平台键（Tauri 用 `darwin`/`windows`/`linux` + 架构）。
fn target_key() -> String {
    let os = match std::env::consts::OS { "macos" => "darwin", other => other };
    let arch = match std::env::consts::ARCH {
        "x86" => "i686",
        "arm" => "armv7",
        other => other,
    };
    format!("{os}-{arch}")
}

/// 清单里缺本平台条目时 Tauri 抛 TargetNotFound/TargetsNotFound，原名对用户没意义；
/// 其它错误原样带出，避免掩盖真正的网络/签名问题。
fn describe_check_error(e: &tauri_plugin_updater::Error) -> String {
    match e {
        tauri_plugin_updater::Error::TargetNotFound(_) | tauri_plugin_updater::Error::TargetsNotFound(_) => {
            format!("新版本清单里还没有 {} 的更新包（可能只发布了其它平台），请稍后再试", target_key())
        }
        _ => format!("检查更新失败: {e}"),
    }
}

#[derive(Serialize)]
pub struct UpdateInfo {
    version: String,
    current: String,
    notes: String,
}

/// 只读检查：有新版本返回 Some，已是最新返回 None。
#[tauri::command]
pub async fn update_check(app: tauri::AppHandle) -> Result<Option<UpdateInfo>, String> {
    let updater = app.updater().map_err(|e| format!("更新器未配置: {e}"))?;
    let found = updater.check().await.map_err(|e| describe_check_error(&e))?;
    Ok(found.map(|u| UpdateInfo {
        version: u.version.clone(),
        current: u.current_version.clone(),
        notes: u.body.clone().unwrap_or_default(),
    }))
}

/// 用户确认后：重新校验 → 下载并安装 → 重启。进度经 `update-progress` 事件上报。
#[tauri::command]
pub async fn update_perform(app: tauri::AppHandle) -> Result<(), String> {
    let updater = app.updater().map_err(|e| format!("更新器未配置: {e}"))?;
    let Some(update) = updater.check().await.map_err(|e| describe_check_error(&e))? else {
        return Ok(());
    };
    let emit = app.clone();
    let mut downloaded: u64 = 0;
    update
        .download_and_install(
            move |len, total| {
                downloaded += len as u64;
                let _ = emit.emit(
                    "update-progress",
                    serde_json::json!({ "downloaded": downloaded, "total": total }),
                );
            },
            || {},
        )
        .await
        .map_err(|e| format!("下载或安装失败: {e}"))?;
    app.restart()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_platform_gets_a_friendly_message() {
        let key = target_key();
        let e = tauri_plugin_updater::Error::TargetsNotFound(vec![format!("{key}-nsis"), key.clone()]);
        let msg = describe_check_error(&e);
        assert!(msg.contains(&key), "{msg}");
        assert!(!msg.contains("platforms"), "不应把内部字段名抛给用户: {msg}");
        // 其它错误照原文带出，不能被「稍后再试」吞掉
        let other = describe_check_error(&tauri_plugin_updater::Error::EmptyEndpoints);
        assert!(other.contains("检查更新失败"), "{other}");
    }
}
