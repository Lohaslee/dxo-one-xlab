//! 远程补丁通道：Gitee 签名清单 → 下载 → 验签与逐文件校验 → 装到本机 → 原子启用。
//!
//! 三条边界：清单和补丁包都走同一个 minisign 公钥；zip 只能含卡上 19 个白名单路径；
//! 启用前用 lut_camera::probe 做包内自检（74 的菜单指纹漂移会在这里被拦下）。
//! 本模块只动 `<数据目录>/patches/`，不碰存储卡。
use crate::patch::{self, Origin, Patch, PatchFile};
use lut_camera::batch::PATCH_PATHS;
use base64::Engine;
use lut_persist::Store;
use serde_json::{json, Value};
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{Emitter, Manager};

const DEFAULT_MANIFEST: &str = "https://gitee.com/Lohaslee/dxo-one-xlab/raw/main/patches/latest.json";
/// 补丁包 ~1.1 MB；给签名后的 zip 留足余量，同时挡住异常大包。
const MAX_ZIP: u64 = 8 * 1024 * 1024;
const MAX_FILE: u64 = 4 * 1024 * 1024;

/// 同一时间只允许一个下载/启用流程。
#[derive(Default)]
pub struct Sync(AtomicBool);

#[derive(serde::Deserialize)]
struct Manifest {
    build: String,
    #[serde(default)]
    date: String,
    firmware: String,
    #[serde(default)]
    app_min: String,
    #[serde(default)]
    notes: String,
    zip: ZipRef,
    signature: String,
}

#[derive(serde::Deserialize)]
struct ZipRef {
    url: String,
    #[serde(default)]
    size: u64,
    sha256: String,
}

fn manifest_url() -> String {
    std::env::var("DXO_PATCH_MANIFEST").unwrap_or_else(|_| DEFAULT_MANIFEST.into())
}

fn version3(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.trim().split('.').map(|x| x.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

fn check_manifest(m: &Manifest) -> Result<(), String> {
    if m.firmware != patch::FIRMWARE { return Err(format!("补丁固件标记不符：{}", m.firmware)); }
    if m.build.is_empty() || m.build.len() > 6 || !m.build.chars().all(|c| c.is_ascii_digit()) {
        return Err("补丁 Build 号非法".into());
    }
    let local_http = m.zip.url.starts_with("http://127.0.0.1") || m.zip.url.starts_with("http://localhost");
    if !m.zip.url.starts_with("https://") && !local_http { return Err("补丁下载地址必须是 https".into()); }
    if m.zip.sha256.len() != 64 || !m.zip.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("补丁清单缺有效 SHA-256".into());
    }
    if m.signature.trim().is_empty() { return Err("补丁清单缺签名".into()); }
    if let (Some(min), Some(cur)) = (version3(&m.app_min), version3(env!("CARGO_PKG_VERSION"))) {
        if min > cur { return Err(format!("该补丁需要 App {}+，请先更新 App", m.app_min)); }
    }
    Ok(())
}

/// 与 tauri 更新插件同样用 rustls；进程级 CryptoProvider 未装时先装上再用。
fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    reqwest::Client::builder().timeout(timeout).build().map_err(|e| format!("初始化网络失败: {e}"))
}

async fn fetch_manifest() -> Result<Option<Manifest>, String> {
    let url = manifest_url();
    let resp = client(Duration::from_secs(20))?.get(&url).send().await.map_err(|e| format!("连接补丁服务器失败: {e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND { return Ok(None); }
    if !resp.status().is_success() { return Err(format!("补丁服务器返回 HTTP {}", resp.status())); }
    let body = resp.bytes().await.map_err(|e| format!("读取补丁清单失败: {e}"))?;
    let m: Manifest = serde_json::from_slice(&body).map_err(|e| format!("补丁清单格式无效: {e}"))?;
    check_manifest(&m)?;
    Ok(Some(m))
}

/// tauri 配置里的 pubkey 是 minisign 公钥文件的 base64，部署时与 App 更新共用同一把钥匙。
fn public_key() -> Result<minisign_verify::PublicKey, String> {
    let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json")).map_err(|e| format!("内置配置无效: {e}"))?;
    let b64 = conf["plugins"]["updater"]["pubkey"].as_str().ok_or("内置配置缺更新公钥")?;
    let text = String::from_utf8(
        base64::engine::general_purpose::STANDARD.decode(b64).map_err(|_| "更新公钥不是有效 base64")?,
    ).map_err(|_| "更新公钥不是文本")?;
    minisign_verify::PublicKey::decode(&text).map_err(|_| "更新公钥无效".into())
}

fn verify_signature(bytes: &[u8], signature: &str) -> Result<(), String> {
    let text = String::from_utf8(
        base64::engine::general_purpose::STANDARD.decode(signature.trim()).map_err(|_| "补丁签名不是有效 base64")?,
    ).map_err(|_| "补丁签名格式无效")?;
    let sig = minisign_verify::Signature::decode(&text).map_err(|_| "补丁签名格式无效")?;
    public_key()?.verify(bytes, &sig, false).map_err(|_| "补丁签名校验失败：文件不是官方发布，已丢弃".to_string())
}

async fn download(url: &str, size_hint: u64, progress: impl Fn(usize, Option<u64>)) -> Result<Vec<u8>, String> {
    let mut resp = client(Duration::from_secs(120))?.get(url).send().await.map_err(|e| format!("下载补丁失败: {e}"))?;
    if !resp.status().is_success() { return Err(format!("下载补丁失败：HTTP {}", resp.status())); }
    let total = resp.content_length().filter(|n| *n > 0).or(Some(size_hint).filter(|n| *n > 0));
    let mut out: Vec<u8> = Vec::new();
    let mut last = 0usize;
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("下载中断: {e}"))? {
        out.extend_from_slice(&chunk);
        if out.len() as u64 > MAX_ZIP { return Err("补丁包超过 8 MB，已中止".into()); }
        if out.len() - last >= 64 * 1024 { last = out.len(); progress(out.len(), total); }
    }
    progress(out.len(), Some(out.len() as u64));
    Ok(out)
}

/// zip 条目必须恰好等于卡上 19 个白名单路径，不允许目录项、重复项或额外文件。
fn unpack(bytes: &[u8]) -> Result<Vec<PatchFile>, String> {
    let mut ar = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("补丁包不是有效的 zip：{e}"))?;
    if ar.len() != PATCH_PATHS.len() { return Err(format!("补丁包文件数 {} ≠ {}", ar.len(), PATCH_PATHS.len())); }
    let mut out: Vec<PatchFile> = Vec::new();
    for i in 0..ar.len() {
        let f = ar.by_index(i).map_err(|e| format!("读取补丁包失败：{e}"))?;
        let name = f.name().map_err(|e| format!("读取补丁包失败：{e}"))?.replace('\\', "/").to_string();
        if f.is_dir() { return Err(format!("补丁包含目录项：{name}")); }
        if !PATCH_PATHS.contains(&name.as_str()) { return Err(format!("补丁包含白名单外路径：{name}")); }
        if out.iter().any(|x| x.path == name) { return Err(format!("补丁包含重复文件：{name}")); }
        if f.size() > MAX_FILE { return Err(format!("补丁文件过大：{name}")); }
        let mut buf = Vec::with_capacity(f.size() as usize);
        f.take(MAX_FILE + 1).read_to_end(&mut buf).map_err(|e| format!("读取补丁文件失败：{e}"))?;
        if buf.len() as u64 > MAX_FILE { return Err(format!("补丁文件过大：{name}")); }
        out.push(PatchFile { sha: Store::hash_bytes(&buf), path: name, bytes: buf });
    }
    Ok(out)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn activate(db: &Path, build: &str, date: &str, files: Vec<PatchFile>, zip_sha: &str) -> Result<(), String> {
    let patch = Patch { build: build.into(), date: date.into(), origin: Origin::Installed, files };
    patch::validate(&patch).map_err(|e| format!("{e}，已拒绝启用"))?;
    let root = patch::patches_dir(db);
    fs::create_dir_all(&root).map_err(|e| format!("创建本机补丁目录失败: {e}"))?;
    let stage = root.join(format!(".staging-{}-{}", std::process::id(), unix_now()));
    let _ = fs::remove_dir_all(&stage);
    for f in &patch.files {
        let target = stage.join(&f.path);
        if let Some(dir) = target.parent() { fs::create_dir_all(dir).map_err(|e| format!("写本机缓存失败: {e}"))?; }
        fs::write(&target, &f.bytes).map_err(|e| format!("写本机缓存失败: {e}"))?;
    }
    // 74 守卫：菜单段登记的指纹必须与包内容一致，否则写卡后滤镜切换会“卡住”
    let profile = lut_camera::probe(&stage).map_err(|e| { let _ = fs::remove_dir_all(&stage); format!("补丁包自检失败：{e}") })?;
    if !profile.known_firmware || !profile.issues.is_empty() {
        let _ = fs::remove_dir_all(&stage);
        let why = if profile.issues.is_empty() { "固件标记不认识".to_string() } else { profile.issues.join("；") };
        return Err(format!("补丁包自检未通过，已拒绝启用：{why}"));
    }
    let doc = json!({"build": build, "date": date, "zip_sha256": zip_sha,
        "files": patch.files.iter().map(|f| json!({"path": f.path, "sha": f.sha})).collect::<Vec<_>>()});
    fs::write(stage.join("patch.json"), doc.to_string()).map_err(|e| format!("写补丁清单失败: {e}"))?;
    let dest = root.join(build);
    if dest.join("patch.json").exists() { fs::remove_dir_all(&dest).map_err(|e| format!("替换旧补丁失败: {e}"))?; }
    fs::rename(&stage, &dest).map_err(|e| { let _ = fs::remove_dir_all(&stage); format!("启用补丁失败: {e}") })?;
    let tmp = root.join("active.json.tmp");
    fs::write(&tmp, json!({"build": build, "installed_at": unix_now(), "zip_sha256": zip_sha}).to_string())
        .map_err(|e| format!("写启用记录失败: {e}"))?;
    fs::rename(&tmp, root.join("active.json")).map_err(|e| format!("写启用记录失败: {e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn patch_remote_check() -> Result<Value, String> {
    let cur = patch::active(&Store::default_db_dir())?;
    let current = json!({"build": cur.build, "date": cur.date, "origin": cur.origin.as_str()});
    let Some(m) = fetch_manifest().await? else {
        return Ok(json!({"state": "none", "current": current, "message": "服务器上暂无补丁清单"}));
    };
    let older = matches!((m.build.parse::<u64>(), cur.build.parse::<u64>()), (Ok(a), Ok(b)) if a < b);
    let state = if m.build == cur.build { "latest" } else if older { "older" } else { "available" };
    Ok(json!({"state": state, "current": current, "build": m.build, "date": m.date, "notes": m.notes,
        "size": m.zip.size, "app_min": m.app_min, "firmware": m.firmware}))
}

#[tauri::command]
pub async fn patch_remote_install(app: tauri::AppHandle, build: String) -> Result<Value, String> {
    let guard = app.state::<Sync>();
    if guard.0.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() { return Err("正在下载或启用补丁，请稍候".into()); }
    let result = run_install(&app, &build).await;
    guard.0.store(false, Ordering::SeqCst);
    result
}

async fn run_install(app: &tauri::AppHandle, build: &str) -> Result<Value, String> {
    if app.state::<crate::cardops::WriteSession>().busy.load(Ordering::SeqCst) { return Err("正在写卡，请稍候再更新补丁".into()); }
    let m = fetch_manifest().await?.ok_or("服务器上暂无补丁清单")?;
    if m.build != build { return Err("补丁清单已更新，请重新检查后再下载".into()); }
    let emit = app.clone();
    let bytes = download(&m.zip.url, m.zip.size, move |done, total| {
        let _ = emit.emit("patch-progress", json!({"downloaded": done, "total": total}));
    }).await?;
    let sha = Store::hash_bytes(&bytes);
    if !sha.eq_ignore_ascii_case(&m.zip.sha256) { return Err("补丁包 SHA-256 不符，已丢弃".into()); }
    verify_signature(&bytes, &m.signature)?;
    let files = unpack(&bytes)?;
    let count = files.len();
    activate(&Store::default_db_dir(), &m.build, &m.date, files, &sha)?;
    Ok(json!({"ok": true, "build": m.build, "date": m.date, "count": count, "zip_sha256": sha, "notes": m.notes}))
}

#[tauri::command]
pub fn patch_remote_reset(app: tauri::AppHandle) -> Result<Value, String> {
    if app.state::<crate::cardops::WriteSession>().busy.load(Ordering::SeqCst) { return Err("正在写卡，请稍候".into()); }
    let record = patch::patches_dir(&Store::default_db_dir()).join("active.json");
    match fs::remove_file(&record) {
        Ok(_) => Ok(json!({"ok": true, "build": patch::bundled().build})),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({"ok": true, "build": patch::bundled().build})),
        Err(e) => Err(format!("恢复内置补丁失败: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 用真实私钥对固定字符串的签名（公开数据，只能验证该串本身）。
    /// 证明 minisign 解析与 tauri signer 输出一致，且配置里的公钥就是这把钥匙。
    const SELFTEST_BLOB: &[u8] = b"dxo-patch-selftest-v1";
    const SELFTEST_SIG: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVURDBHaXB3MzRNWnRHM3ZsZ21RYlJzenp4WUJORU1vZlVsVTNlZzVOZ0ttVk5xM21KN1B3TWFQZ1N1ekZ5Q1ozNnpwNnJoNFJOTzVnRFROQVdpQndpUGhOSDBmWmViNFFrPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk1NjkwNzg5CWZpbGU6ZHhvLXNlbGZ0ZXN0LmJpbgpnT1MxZFRIQnltUnlKRHArRUhJL016Z3pYM1YvZUpWeEpoeW5HdDUwSTk5aTk1bjF6a2tRQnBEVlM1UFNwOGwvQzB6ZzRxYnh2bXpMZzdkWmxKWnlBQT09Cg==";

    #[test]
    fn config_pubkey_verifies_a_real_tauri_signature() {
        verify_signature(SELFTEST_BLOB, SELFTEST_SIG).unwrap();
        let mut tampered = SELFTEST_BLOB.to_vec(); tampered[0] ^= 1;
        assert!(verify_signature(&tampered, SELFTEST_SIG).unwrap_err().contains("签名校验失败"));
        let text = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(SELFTEST_SIG).unwrap()).unwrap();
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let mut sig_line = lines[1].clone().into_bytes();
        sig_line[8] = if sig_line[8] == b'A' { b'B' } else { b'A' };
        lines[1] = String::from_utf8(sig_line).unwrap();
        let forged = base64::engine::general_purpose::STANDARD.encode(lines.join("\n"));
        assert!(verify_signature(SELFTEST_BLOB, &forged).is_err());
    }

    fn zip_of(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in entries {
            w.start_file(name, opts).unwrap();
            w.write_all(bytes).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn bundled_entries() -> Vec<(String, Vec<u8>)> {
        patch::bundled().files.into_iter().map(|f| (f.path, f.bytes)).collect()
    }

    #[test]
    fn unpack_accepts_exact_bundle_and_rejects_everything_else() {
        let files = unpack(&zip_of(&bundled_entries())).unwrap();
        assert_eq!(files.len(), 19);
        let mut extra = bundled_entries(); extra.push(("evil.ash".into(), b"x".to_vec()));
        assert!(unpack(&zip_of(&extra)).unwrap_err().contains("文件数"));
        let mut swapped = bundled_entries(); swapped[0].0 = "DCIM/photo.jpg".into();
        assert!(unpack(&zip_of(&swapped)).unwrap_err().contains("白名单外"));
        assert!(unpack(b"not a zip").is_err());
    }

    #[test]
    fn activate_rejects_fingerprint_drift_and_applies_a_clean_package() {
        let db = tempfile::tempdir().unwrap();
        let files = patch::bundled().files;
        // 换掉一个 LUT、菜单登记没跟着改：74 的失效模式，必须在启用前拦下
        let mut drift = files.iter().map(|f| PatchFile { path: f.path.clone(), sha: f.sha.clone(), bytes: f.bytes.clone() }).collect::<Vec<_>>();
        let lut = drift.iter_mut().find(|f| f.path == "DXO_FILTERS/lut_gold.bin").unwrap();
        lut.bytes[0] ^= 0xff; lut.sha = Store::hash_bytes(&lut.bytes);
        let err = activate(db.path(), "73", "2026-11-26", drift, "0").unwrap_err();
        assert!(err.contains("自检未通过"), "{err}");
        assert!(patch::active(db.path()).unwrap().build == "72");
        assert!(!patch::patches_dir(db.path()).join("73").exists());
        // 正常包：启用后 active 指向它，暂存目录不残留
        activate(db.path(), "73", "2026-11-26", files, "0").unwrap();
        let p = patch::active(db.path()).unwrap();
        assert_eq!((p.build.as_str(), p.origin.as_str()), ("73", "installed"));
        assert!(patch::patches_dir(db.path()).join("73").join("patch.json").is_file());
        assert!(fs::read_dir(patch::patches_dir(db.path())).unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".staging")));
        // 重复启用同一 Build 允许覆盖
        activate(db.path(), "73", "2026-11-26", patch::bundled().files, "0").unwrap();
    }

    #[test]
    fn manifest_rules_reject_plain_http_wrong_firmware_and_newer_app_requirement() {
        let ok = format!(r#"{{"build":"73","date":"2026-11-26","firmware":"{}","app_min":"0.1.0","notes":"n",
            "zip":{{"url":"https://gitee.com/x/y/releases/download/patch-73/p.zip","size":1,"sha256":"{}"}},"signature":"x"}}"#,
            patch::FIRMWARE, "a".repeat(64));
        let m: Manifest = serde_json::from_str(&ok).unwrap();
        check_manifest(&m).unwrap();
        let m2: Manifest = serde_json::from_str(&ok.replace("https://gitee.com", "http://evil.example")).unwrap();
        assert!(check_manifest(&m2).unwrap_err().contains("https"));
        let m3: Manifest = serde_json::from_str(&ok.replace(patch::FIRMWARE, "other-firmware")).unwrap();
        assert!(check_manifest(&m3).unwrap_err().contains("固件"));
        let m4: Manifest = serde_json::from_str(&ok.replace("\"0.1.0\"", "\"99.0.0\"")).unwrap();
        assert!(check_manifest(&m4).unwrap_err().contains("更新 App"));
        let m5: Manifest = serde_json::from_str(&ok.replace("\"73\"", "\"../73\"")).unwrap();
        assert!(check_manifest(&m5).unwrap_err().contains("Build"));
    }

    /// 手工验收：先 `./dist/build-patch.sh <build> "说明"` 产出 zip + 签名 + patches/latest.json，
    /// 再 `DXO_E2E_ZIP=... DXO_E2E_MANIFEST=... cargo test -p dxo-app -- --ignored real_signed_patch`。
    /// 用本机 127.0.0.1 服务清单与 zip，跑通「拉清单 → 下载 → 验签 → 解包 → 自检 → 启用」。
    #[test]
    #[ignore = "需要真实签名的补丁产物（见 dist/build-patch.sh）"]
    fn real_signed_patch_passes_the_whole_channel() {
        let zip_path = std::env::var("DXO_E2E_ZIP").expect("设 DXO_E2E_ZIP");
        let man_path = std::env::var("DXO_E2E_MANIFEST").expect("设 DXO_E2E_MANIFEST");
        let zip = fs::read(&zip_path).unwrap();
        let published = fs::read(&man_path).unwrap();
        let m0: Manifest = serde_json::from_slice(&published).unwrap();
        check_manifest(&m0).unwrap(); // 发布脚本产出的清单本身要合法
        assert_eq!(Store::hash_bytes(&zip), m0.zip.sha256.to_lowercase());

        let mut doc: Value = serde_json::from_slice(&published).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        doc["zip"]["url"] = json!(format!("{base}/patch.zip"));
        let manifest = doc.to_string().into_bytes();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        sock.set_nonblocking(false).unwrap(); // macOS 上 accept 会继承非阻塞
                        let mut buf = [0u8; 2048];
                        let n = sock.read(&mut buf).unwrap_or(0);
                        let head = String::from_utf8_lossy(&buf[..n]).to_string();
                        let body = if head.contains("latest.json") { &manifest } else { &zip };
                        let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
                        let _ = sock.write_all(body);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        std::env::set_var("DXO_PATCH_MANIFEST", format!("{base}/latest.json"));
        let m = tauri::async_runtime::block_on(fetch_manifest()).unwrap().expect("清单应可读");
        let bytes = tauri::async_runtime::block_on(download(&m.zip.url, m.zip.size, |_, _| {})).unwrap();
        std::env::remove_var("DXO_PATCH_MANIFEST");
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();

        assert_eq!(m.build, m0.build);
        assert_eq!(Store::hash_bytes(&bytes), m.zip.sha256.to_lowercase());
        verify_signature(&bytes, &m.signature).unwrap();
        let mut bad = bytes.clone(); bad[bytes.len() / 2] ^= 0xff;
        assert!(verify_signature(&bad, &m.signature).is_err());
        let db = tempfile::tempdir().unwrap();
        activate(db.path(), &m.build, &m.date, unpack(&bytes).unwrap(), &m.zip.sha256).unwrap();
        assert_eq!(patch::active(db.path()).unwrap().build, m.build);
    }

    /// 验 Windows 更新包签名（手动运行）：CI 上无钥匙，产物回到本机补签后再验。
    /// DXO_UPDATER_EXE=/path/*-setup.exe DXO_UPDATER_SIG=/path/*-setup.exe.sig \
    ///   cargo test -p dxo-app updater_artifact_signature_verifies_against_conf_pubkey -- --ignored --nocapture
    #[test]
    #[ignore]
    fn updater_artifact_signature_verifies_against_conf_pubkey() {
        let exe = std::env::var("DXO_UPDATER_EXE").expect("DXO_UPDATER_EXE 未设置");
        let sig = std::env::var("DXO_UPDATER_SIG").expect("DXO_UPDATER_SIG 未设置");
        let bytes = std::fs::read(&exe).expect("读更新包失败");
        let signature = std::fs::read_to_string(&sig).expect("读签名失败");
        verify_signature(&bytes, &signature).expect("更新包签名对不上配置里的公钥");
        let mut bad = bytes;
        let mid = bad.len() / 2;
        bad[mid] ^= 0xff;
        assert!(verify_signature(&bad, &signature).is_err(), "篡改后的包必须验签失败");
        eprintln!("UPDATER_SIG_OK {exe} ({} B)", bad.len());
    }
}
