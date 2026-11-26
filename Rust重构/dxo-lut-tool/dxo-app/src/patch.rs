//! Lightning 完整包：内置 72 与远程已安装包的统一装载、只读预检及一次确认安装。
use crate::cardops::WriteSession;
use lut_camera::batch::{self, BatchFile};
use lut_persist::Store;
use serde_json::{json, Value};
use std::{collections::HashSet, fs, path::Path, sync::atomic::Ordering};
use tauri::Manager;

include!(concat!(env!("OUT_DIR"), "/lightning_bundle.rs"));
pub const FIRMWARE: &str = "lightning-ecef5ef809";
const BUILTIN_BUILD: &str = "72";
const BUILTIN_DATE: &str = "2026-11-17";
const CREDITS: &str = include_str!("../../../../DEPENDENCIES.md");

/// 一个补丁文件：卡上相对路径 + 期望 SHA-256 + 字节。
#[derive(Debug)]
pub struct PatchFile { pub path: String, pub sha: String, pub bytes: Vec<u8> }

/// 可安装的整包：要么随 App 编译的内置 72，要么从远程通道安装到本机。
pub struct Patch { pub build: String, pub date: String, pub origin: Origin, pub files: Vec<PatchFile> }

#[derive(PartialEq, Eq)]
pub enum Origin { Bundled, Installed }

impl Origin { pub fn as_str(&self) -> &'static str { if *self == Origin::Bundled { "bundled" } else { "installed" } } }

pub fn bundled() -> Patch {
    Patch {
        build: BUILTIN_BUILD.into(),
        date: BUILTIN_DATE.into(),
        origin: Origin::Bundled,
        files: BUNDLE.iter().map(|(p, sha, b)| PatchFile { path: (*p).into(), sha: (*sha).into(), bytes: b.to_vec() }).collect(),
    }
}

/// 任何来源的整包都必须恰好覆盖卡上 19 个白名单文件，且逐文件哈希一致。
pub fn validate(p: &Patch) -> Result<(), String> {
    let paths: HashSet<&str> = p.files.iter().map(|f| f.path.as_str()).collect();
    if paths.len() != 19 || paths != batch::PATCH_PATHS.iter().copied().collect() {
        return Err("补丁清单不完整：必须覆盖 19 个标准文件".into());
    }
    for f in &p.files {
        if Store::hash_bytes(&f.bytes) != f.sha { return Err(format!("补丁文件校验失败: {}", f.path)); }
    }
    Ok(())
}

pub fn patches_dir(db: &Path) -> std::path::PathBuf { db.join("patches") }

/// 当前生效的补丁：`<数据目录>/patches/active.json` 存在则用它，否则用内置 72。
/// 已安装包损坏时报错而不是静默回落，避免用户以为在装新版却写入了旧包。
pub fn active(db: &Path) -> Result<Patch, String> {
    let record = patches_dir(db).join("active.json");
    let Ok(text) = fs::read_to_string(&record) else {
        let b = bundled();
        validate(&b).map_err(|e| format!("{e}，请重新安装 App"))?;
        return Ok(b);
    };
    let doc: Value = serde_json::from_str(&text).map_err(|e| format!("已安装补丁记录损坏：{e}；可在「更新补丁」恢复内置补丁"))?;
    let build = doc["build"].as_str().ok_or("已安装补丁记录缺 Build 号；可在「更新补丁」恢复内置补丁")?;
    installed(db, build).map_err(|e| format!("{e}；可在「更新补丁」恢复内置补丁或重新下载"))
}

fn installed(db: &Path, build: &str) -> Result<Patch, String> {
    if build.is_empty() || !build.chars().all(|c| c.is_ascii_digit()) { return Err(format!("补丁编号非法: {build}")); }
    let dir = patches_dir(db).join(build);
    let text = fs::read_to_string(dir.join("patch.json")).map_err(|_| format!("已安装补丁 Build {build} 缺少清单"))?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| format!("Build {build} 清单无效：{e}"))?;
    let date = doc["date"].as_str().unwrap_or("").to_string();
    let rows = doc["files"].as_array().ok_or(format!("Build {build} 清单缺文件表"))?;
    let mut files = Vec::new();
    for row in rows {
        let path = row["path"].as_str().ok_or("清单缺文件路径")?;
        // 先验白名单再读盘，清单里的路径不可能把读取带出补丁目录。
        if !batch::PATCH_PATHS.contains(&path) { return Err(format!("清单含白名单外路径: {path}")); }
        let sha = row["sha"].as_str().ok_or("清单缺文件指纹")?;
        let bytes = fs::read(dir.join(path)).map_err(|_| format!("已安装补丁缺少文件 {path}"))?;
        files.push(PatchFile { path: path.into(), sha: sha.into(), bytes });
    }
    let p = Patch { build: build.into(), date, origin: Origin::Installed, files };
    validate(&p).map_err(|e| format!("已安装补丁损坏：{e}"))?;
    Ok(p)
}

#[derive(serde::Serialize)]
struct Disk {
    device: String,
    uuid: String,
    filesystem: String,
    #[serde(skip)]
    free: u64,
}

/// macOS：把 `diskutil info -plist` 的输出整理成卷事实，判定交给平台共用策略。
#[cfg(not(windows))]
fn disk_from_plist(v: &plist::Value, mount: &str) -> Result<Disk, String> {
    let d = v.as_dictionary().ok_or("无法读取存储卡信息")?;
    let s = |k| d.get(k).and_then(plist::Value::as_string).unwrap_or("").to_string();
    let b = |k| d.get(k).and_then(plist::Value::as_boolean);
    let facts = lut_camera::volume::VolumeFacts {
        mount_matches: s("MountPoint") == mount,
        internal: b("Internal"),
        writable_volume: b("WritableVolume"),
        writable_media: b("WritableMedia"),
        fs_type: s("FilesystemType").to_lowercase(),
        fs_name: s("FilesystemName"),
        free_bytes: d.get("VolumeFreeSpace").or_else(|| d.get("FreeSpace"))
            .and_then(plist::Value::as_unsigned_integer),
        device: s("DeviceIdentifier"),
        volume_uuid: s("VolumeUUID"),
        label: s("Volume Name"),
    };
    lut_camera::volume::assess_camera_card(&facts)?;
    if facts.device.trim().is_empty() {
        return Err("存储卡身份信息不完整：无法读取 macOS 设备标识".into());
    }
    Ok(Disk { device: facts.device, uuid: facts.volume_uuid, filesystem: facts.fs_type, free: facts.free_bytes.unwrap_or(0) })
}

/// 所选路径必须是「已挂载的外置卷根」：macOS 走 diskutil，Windows 走卷/存储查询。
/// 普通目录、符号链接、系统盘一律不得作为相机卡。
fn mounted_disk(root: &Path) -> Result<Disk, String> {
    #[cfg(windows)]
    {
        let facts = lut_camera::volume::query_volume(root)?;
        lut_camera::volume::assess_camera_card(&facts)?;
        return Ok(Disk { device: facts.device, uuid: facts.volume_uuid, filesystem: facts.fs_type, free: facts.free_bytes.unwrap_or(0) });
    }
    #[cfg(not(windows))]
    {
        if root.parent() != Some(Path::new("/Volumes")) || root.canonicalize().map_err(|e| e.to_string())? != root {
            return Err("请选择 /Volumes 下的已挂载相机卡，不能选择目录或符号链接".into());
        }
        let o = std::process::Command::new("/usr/sbin/diskutil").args(["info", "-plist"]).arg(root)
            .output().map_err(|e| format!("读卡信息失败: {e}"))?;
        if !o.status.success() { return Err("存储卡已拔出或未挂载".into()); }
        let v = plist::Value::from_reader_xml(o.stdout.as_slice()).map_err(|e| format!("读卡信息无效: {e}"))?;
        disk_from_plist(&v, root.to_str().ok_or("挂载路径无效")?)
    }
}

struct Prepared { reply: Value, files: Vec<BatchFile>, build: String }

fn prepare(root: &Path, disk: Disk, patch: &Patch) -> Result<Prepared, String> {
    validate(patch)?;
    let dcim = root.join("DCIM");
    if !fs::symlink_metadata(&dcim).is_ok_and(|m| m.file_type().is_dir()) {
        return Err("未找到 DCIM 相机照片目录。请先在相机中格式化存储卡并拍照，再插卡安装".into());
    }
    batch::validate_patch_layout(root).map_err(|e| e.to_string())?;
    if disk.free < 5 * 1024 * 1024 { return Err("存储卡剩余空间不足 5 MB".into()); }
    // 不覆盖其它补丁的开机入口，也不把 USB-C 原生版误作 Lightning 升级。
    if batch::before_sha(&root.join("autoexec.ash")).map_err(|e| e.to_string())?.is_some() {
        let boot = fs::read_to_string(root.join("autoexec.ash")).map_err(|_| "无法识别已有启动补丁，请先检查并备份原补丁")?;
        if !boot.contains("c:\\ph_probe.ash") || !boot.contains("c:\\dxot\\m01.ash") {
            return Err("检测到其它或无法识别的启动补丁，不能混装。USB-C 原生机身不适用本套".into());
        }
    }
    let mut files = Vec::new();
    let mut rows = Vec::new();
    let mut snapshot = Vec::new();
    for f in &patch.files {
        let path = f.path.as_str();
        let before = batch::before_sha(&root.join(path)).map_err(|e| e.to_string())?;
        let preserve = path == "touch_prefs.bin" && before.is_some();
        let action = if preserve { "保留设置" } else if before.as_deref() == Some(f.sha.as_str()) { "已一致" }
            else if before.is_some() { "替换" } else { "新增" };
        rows.push(json!({"file": path, "bytes": f.bytes.len(), "sha": f.sha, "action": action}));
        snapshot.push(json!([path, before, f.sha]));
        if !preserve {
            files.push(BatchFile { path: path.into(), bytes: f.bytes.clone(), before_sha: before });
        }
    }
    // 最后发布启动入口；完整回读前不提示可拔卡。
    files.sort_by_key(|f| f.path == "autoexec.ash");
    let dirs: Vec<_> = ["DXO_FILTERS", "dxot", "PH_DIAG"].into_iter().filter(|d| !root.join(d).exists()).collect();
    // 卷身份参与指纹：Windows 上换卡即使盘符相同，卷 GUID/序列号也会变化，须重新确认；换补丁版本同样失效
    let identity = lut_camera::volume::card_identity(root).map_err(|e| e.to_string())?;
    let current = lut_camera::probe(root).ok().and_then(|p| p.build_tag);
    // 补丁内容也参与指纹：同号 Build 被重新发布时，旧确认单不得沿用
    let content: Vec<&str> = patch.files.iter().map(|f| f.sha.as_str()).collect();
    let salt = format!("patch-full-{}", Store::hash_bytes(content.join(",").as_bytes()));
    let digest = Store::hash_bytes(&serde_json::to_vec(&json!([salt, identity, disk, snapshot, dirs])).map_err(|e| e.to_string())?);
    let reply = json!({"build": patch.build, "date": patch.date, "origin": patch.origin.as_str(),
        "firmware": "3.2.0 (ecef5ef809)", "mount": root.to_string_lossy(),
        "device": disk.device, "filesystem": disk.filesystem, "free_mb": disk.free / 1024 / 1024,
        "current_build": current, "files": rows, "write_count": files.len(), "create_dirs": dirs,
        "preserve_prefs": root.join("touch_prefs.bin").exists(), "digest": digest});
    Ok(Prepared { reply, files, build: patch.build.clone() })
}

fn install(db: &Path, root: &Path, p: Prepared, fault: &dyn lut_camera::FaultInjector) -> Result<Value, String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_nanos();
    let backup = db.join("card_backups").join(format!("patch{}-{nanos}-{}", p.build, std::process::id()));
    batch::write_patch_batch(root, &p.files, &backup, fault)?;
    let warning = crate::cardops::reset_plan(db, &root.to_string_lossy()).err();
    Ok(json!({"ok": true, "build": p.build, "written": p.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
        "backup_dir": backup.to_string_lossy(), "warning": warning}))
}

fn prepare_confirmed(root: &Path, disk: Disk, patch: &Patch, digest: &str) -> Result<Prepared, String> {
    let p = prepare(root, disk, patch)?;
    if p.reply["digest"].as_str() != Some(digest) { return Err("未写入：存储卡或目标文件已变化，请重新预检确认".into()); }
    Ok(p)
}

fn patch_info_at(db: &Path) -> Result<Value, String> {
    let p = active(db)?;
    let filters: Vec<_> = p.files.iter().filter_map(|f| f.path.strip_prefix("DXO_FILTERS/lut_").and_then(|p| p.strip_suffix(".bin"))).collect();
    Ok(json!({"build": p.build, "date": p.date, "origin": p.origin.as_str(), "count": p.files.len(),
        "bundled_build": BUILTIN_BUILD, "bundled_date": BUILTIN_DATE,
        "firmware": "3.2.0 (ecef5ef809)", "credits": CREDITS, "filters": filters,
        "platform": std::env::consts::OS,
        "eject_hint": lut_camera::volume::EJECT_UI_HINT}))
}

#[tauri::command]
pub fn patch_info() -> Result<Value, String> {
    patch_info_at(&Store::default_db_dir())
}

#[tauri::command]
pub async fn patch_plan(app: tauri::AppHandle, mount: String) -> Result<Value, String> {
    if app.state::<WriteSession>().busy.load(Ordering::SeqCst) { return Err("正在写卡，请稍候".into()); }
    let m = mount.clone();
    let mut p = tauri::async_runtime::spawn_blocking(move || {
        let root = Path::new(&m);
        let patch = active(&Store::default_db_dir())?;
        let prepared = prepare(root, mounted_disk(root)?, &patch)?;
        Ok::<_, String>(prepared.reply)
    }).await.map_err(|e| format!("预检线程失败: {e}"))??;
    let digest = p["digest"].as_str().ok_or("预检指纹缺失")?;
    p["confirmation_token"] = json!(app.state::<WriteSession>().issue(&mount, digest));
    Ok(p)
}

#[tauri::command]
pub async fn patch_install(app: tauri::AppHandle, mount: String, confirmation_token: String, firmware: String) -> Result<Value, String> {
    let state = app.state::<WriteSession>();
    if state.busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() { return Err("正在写卡，请勿重复提交".into()); }
    let result = async {
        if firmware != FIRMWARE { return Err("请先确认 Lightning 机身及 ecef5ef809 固件".into()); }
        if !app.state::<crate::Session>().pending.lock().unwrap().is_empty() { return Err("请先保存未保存参数".into()); }
        let digest = state.consume(&mount, &confirmation_token)?;
        tauri::async_runtime::spawn_blocking(move || {
            let root = Path::new(&mount);
            let db = Store::default_db_dir();
            let patch = active(&db)?;
            let p = prepare_confirmed(root, mounted_disk(root)?, &patch, &digest)?;
            let mut res = install(&db, root, p, &lut_camera::NoFault)?;
            if let Err(e) = lut_camera::volume::sync_volume(root) {
                res["warning"] = json!(format!(
                    "文件已回读一致，但系统刷盘未确认（{e}）；请{}后再拔卡",
                    lut_camera::volume::EJECT_UI_HINT
                ));
            }
            Ok(res)
        }).await.map_err(|e| format!("安装线程异常，请保留卡并检查本地备份: {e}"))?
    }.await;
    state.busy.store(false, Ordering::SeqCst);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    fn disk() -> Disk { Disk { device: "disk-test".into(), uuid: "test-volume".into(), filesystem: "exfat".into(), free: 10 * 1024 * 1024 } }
    fn card() -> tempfile::TempDir {
        let v = tempfile::tempdir().unwrap();
        fs::create_dir(v.path().join("DCIM")).unwrap();
        fs::write(v.path().join("DCIM/photo.jpg"), b"precious-photo").unwrap();
        v
    }
    fn snapshot(root: &Path) -> std::collections::BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, String>) {
            for e in fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path(); let rel = p.strip_prefix(root).unwrap().to_string_lossy().to_string();
                if p.is_dir() { out.insert(format!("{rel}/"), "dir".into()); walk(root, &p, out); }
                else { out.insert(rel, Store::hash_bytes(&fs::read(p).unwrap())); }
            }
        }
        let mut out = std::collections::BTreeMap::new(); walk(root, root, &mut out); out
    }
    #[test]
    fn full_install_and_upgrade_preserve_user_content_and_have_backups() {
        validate(&bundled()).unwrap();
        let v = card(); let db = tempfile::tempdir().unwrap();
        let before = snapshot(v.path());
        let fresh = prepare(v.path(), disk(), &bundled()).unwrap();
        assert_eq!(snapshot(v.path()), before); // 只读预检不创建目录
        assert_eq!(fresh.files.len(), 19);
        assert_eq!(fresh.files.last().unwrap().path, "autoexec.ash");
        let result = install(db.path(), v.path(), fresh, &lut_camera::NoFault).unwrap();
        assert!(Path::new(result["backup_dir"].as_str().unwrap()).join("journal.json").exists());
        for (p, sha, _) in BUNDLE { assert_eq!(Store::hash_bytes(&fs::read(v.path().join(p)).unwrap()), *sha); }
        let profile = lut_camera::probe(v.path()).unwrap();
        assert_eq!(profile.build_tag.as_deref(), Some("72")); assert_eq!(profile.n_slots, 11);
        assert!(v.path().join("PH_DIAG").is_dir());
        fs::write(v.path().join("touch_prefs.bin"), b"user-preferences").unwrap();
        fs::write(v.path().join("ph_last.bin"), b"last-filter-memory").unwrap();
        fs::write(v.path().join("DXO_FILTERS/lut_custom.bin"), b"custom-filter").unwrap();
        fs::write(v.path().join("DXO_FILTERS/lut_gold.bin"), b"custom-same-name").unwrap();
        let p = prepare(v.path(), disk(), &bundled()).unwrap(); assert_eq!(p.files.len(), 18);
        let result = install(db.path(), v.path(), p, &lut_camera::NoFault).unwrap();
        assert_eq!(fs::read(v.path().join("touch_prefs.bin")).unwrap(), b"user-preferences");
        assert_eq!(fs::read(v.path().join("ph_last.bin")).unwrap(), b"last-filter-memory");
        assert_eq!(fs::read(v.path().join("DXO_FILTERS/lut_custom.bin")).unwrap(), b"custom-filter");
        assert_eq!(fs::read(v.path().join("DCIM/photo.jpg")).unwrap(), b"precious-photo");
        let journal = fs::read_to_string(Path::new(result["backup_dir"].as_str().unwrap()).join("journal.json")).unwrap();
        assert!(journal.contains(&Store::hash_bytes(b"custom-same-name")));
        let before = snapshot(v.path());
        install(db.path(), v.path(), prepare(v.path(), disk(), &bundled()).unwrap(), &lut_camera::NoFault).unwrap();
        assert_eq!(before, snapshot(v.path())); // 重复安装字节不变
    }
    struct FailNth { count: AtomicUsize, n: usize }
    impl lut_camera::FaultInjector for FailNth {
        fn check(&self, p: lut_camera::FaultPoint) -> Result<(), lut_camera::CameraError> {
            if p == lut_camera::FaultPoint::Readback && self.count.fetch_add(1, Ordering::SeqCst) == self.n {
                Err(lut_camera::CameraError::InjectedFault(p))
            } else { Ok(()) }
        }
    }
    #[test]
    fn failure_at_each_file_restores_fresh_and_upgrade_cards() {
        for upgraded in [false, true] {
            for n in 0..19 {
                let v = card(); let db = tempfile::tempdir().unwrap();
                if upgraded {
                    install(db.path(), v.path(), prepare(v.path(), disk(), &bundled()).unwrap(), &lut_camera::NoFault).unwrap();
                    fs::write(v.path().join("ph_menu.bin"), b"old-custom-menu").unwrap();
                    fs::write(v.path().join("DXO_FILTERS/lut_gold.bin"), b"old-gold").unwrap();
                }
                let before = snapshot(v.path()); let p = prepare(v.path(), disk(), &bundled()).unwrap();
                if n >= p.files.len() { continue; }
                let err = install(db.path(), v.path(), p, &FailNth { count: AtomicUsize::new(0), n }).unwrap_err();
                assert!(err.contains("全部回滚"), "{err}"); assert_eq!(before, snapshot(v.path()), "file {n}");
            }
        }
    }
    #[test]
    fn stale_confirmation_wrong_card_and_unknown_boot_are_read_only() {
        let a = card(); let b = card();
        let p = prepare(a.path(), disk(), &bundled()).unwrap(); let digest = p.reply["digest"].as_str().unwrap();
        assert!(prepare_confirmed(b.path(), disk(), &bundled(), digest).is_err());
        fs::write(a.path().join("ph_menu.bin"), b"changed-after-confirmation").unwrap();
        assert!(prepare_confirmed(a.path(), disk(), &bundled(), digest).is_err());
        fs::write(a.path().join("autoexec.ash"), b"unknown-or-usbc-patch").unwrap();
        let before = snapshot(a.path()); assert!(prepare(a.path(), disk(), &bundled()).is_err());
        assert_eq!(before, snapshot(a.path()));
        let blank = tempfile::tempdir().unwrap(); assert!(prepare(blank.path(), disk(), &bundled()).is_err());
        let mut small = disk(); small.free = 1; assert!(prepare(b.path(), small, &bundled()).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn symlinks_protected_files_and_backup_on_card_are_rejected() {
        for name in ["DXO_FILTERS", "dxot", "PH_DIAG", "touch_prefs.bin", "ph_menu.bin"] {
            let v = card(); let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), v.path().join(name)).unwrap();
            assert!(prepare(v.path(), disk(), &bundled()).is_err(), "{name}");
        }
        let v = card(); let db = tempfile::tempdir().unwrap();
        for name in ["DCIM/photo.jpg", "ph_last.bin", "../escape", "dxot/unknown.bin"] {
            let f = BatchFile { path: name.into(), bytes: vec![1], before_sha: None };
            assert!(batch::write_patch_batch(v.path(), &[f], &db.path().join("backup"), &lut_camera::NoFault).is_err());
        }
        let p = prepare(v.path(), disk(), &bundled()).unwrap(); let before = snapshot(v.path());
        assert!(install(v.path(), v.path(), p, &lut_camera::NoFault).is_err());
        assert_eq!(before, snapshot(v.path()));
        fs::write(v.path().join("touch_prefs.bin"), b"prefs").unwrap();
        let f = BatchFile { path: "touch_prefs.bin".into(), bytes: vec![1], before_sha: batch::before_sha(&v.path().join("touch_prefs.bin")).unwrap() };
        assert!(batch::write_patch_batch(v.path(), &[f], &db.path().join("backup"), &lut_camera::NoFault).is_err());
    }
    #[cfg(not(windows))]
    #[test]
    fn disk_preflight_rejects_wrong_mount_fs_internal_and_readonly() {
        let mut v: plist::Value = plist::from_bytes(br#"<?xml version="1.0"?><plist version="1.0"><dict>
            <key>Internal</key><false/><key>WritableVolume</key><true/><key>WritableMedia</key><true/>
            <key>MountPoint</key><string>/Volumes/CARD</string><key>FilesystemType</key><string>exfat</string>
            <key>DeviceIdentifier</key><string>disk99s1</string><key>VolumeUUID</key><string>test</string>
            <key>VolumeFreeSpace</key><integer>9999999</integer></dict></plist>"#).unwrap();
        assert!(disk_from_plist(&v, "/Volumes/CARD").is_ok());
        assert!(disk_from_plist(&v, "/Volumes/OTHER").is_err());
        let device = v.as_dictionary_mut().unwrap().remove("DeviceIdentifier").unwrap();
        assert!(disk_from_plist(&v, "/Volumes/CARD").is_err_and(|e| e.contains("macOS 设备标识")));
        v.as_dictionary_mut().unwrap().insert("DeviceIdentifier".into(), device);
        for (key, bad) in [("Internal", plist::Value::Boolean(true)), ("WritableVolume", plist::Value::Boolean(false)),
            ("FilesystemType", plist::Value::String("apfs".into())), ("WritableMedia", plist::Value::Boolean(false))] {
            let old = v.as_dictionary_mut().unwrap().insert(key.into(), bad).unwrap();
            assert!(disk_from_plist(&v, "/Volumes/CARD").is_err());
            v.as_dictionary_mut().unwrap().insert(key.into(), old);
        }
        v.as_dictionary_mut().unwrap().insert("FilesystemType".into(), plist::Value::String("msdos".into()));
        v.as_dictionary_mut().unwrap().insert("FilesystemName".into(), plist::Value::String("MS-DOS FAT32".into()));
        assert!(disk_from_plist(&v, "/Volumes/CARD").is_ok());
        v.as_dictionary_mut().unwrap().insert("FilesystemName".into(), plist::Value::String("MS-DOS FAT16".into()));
        assert!(disk_from_plist(&v, "/Volumes/CARD").is_err());
    }

    #[test]
    fn patch_info_reports_platform_eject_wording() {
        let info = patch_info_at(tempfile::tempdir().unwrap().path()).unwrap();
        let hint = info["eject_hint"].as_str().unwrap().to_string();
        assert!(!hint.is_empty());
        // Windows 的安装说明不得沿用「访达」；macOS 保持原文
        assert_eq!(hint.contains("访达"), cfg!(not(windows)), "弹出文案与平台不符: {hint}");
        // 前端按它决定「Finder / 资源管理器」等系统措辞
        assert_eq!(info["platform"].as_str(), Some(std::env::consts::OS));
    }

    /// 把整包写到 `<db>/patches/<build>/` 并登记 active.json，模拟远程通道装好的状态。
    fn install_to_db(db: &Path, build: &str) {
        let dir = patches_dir(db).join(build);
        fs::create_dir_all(&dir).unwrap();
        let mut rows = Vec::new();
        for (path, sha, bytes) in BUNDLE {
            fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            fs::write(dir.join(path), bytes).unwrap();
            rows.push(json!({"path": path, "sha": sha}));
        }
        fs::write(dir.join("patch.json"), json!({"build": build, "date": "2026-11-26", "files": rows}).to_string()).unwrap();
        fs::write(patches_dir(db).join("active.json"), json!({"build": build}).to_string()).unwrap();
    }

    #[test]
    fn installed_patch_overrides_bundled_and_corruption_is_loud() {
        let db = tempfile::tempdir().unwrap();
        let b = active(db.path()).unwrap();
        assert_eq!((b.build.as_str(), b.origin.as_str()), ("72", "bundled"));
        install_to_db(db.path(), "73");
        let p = active(db.path()).unwrap();
        assert_eq!((p.build.as_str(), p.date.as_str(), p.origin.as_str()), ("73", "2026-11-26", "installed"));
        assert_eq!(patch_info_at(db.path()).unwrap()["build"], "73");
        // 装好后卡包内容变了 → 必须报错并提示恢复，而不是悄悄退回内置 72
        fs::write(patches_dir(db.path()).join("73").join("ph_menu.bin"), b"tampered").unwrap();
        let err = active(db.path()).err().unwrap();
        assert!(err.contains("恢复内置补丁"), "{err}");
        // 记录里的 Build 号会拼进路径，必须拒绝非数字
        fs::write(patches_dir(db.path()).join("active.json"), json!({"build": "../72"}).to_string()).unwrap();
        assert!(active(db.path()).is_err());
    }

    #[test]
    fn digest_binds_patch_content_so_reissued_build_reconfirms() {
        let v = card();
        let d1 = prepare(v.path(), disk(), &bundled()).unwrap().reply["digest"].clone();
        let mut alt = bundled();
        let f = alt.files.iter_mut().find(|f| f.path == "ph_menu.bin").unwrap();
        f.bytes[0] ^= 0xff; f.sha = Store::hash_bytes(&f.bytes);
        let d2 = prepare(v.path(), disk(), &alt).unwrap().reply["digest"].clone();
        assert_ne!(d1, d2);
    }

    /// 74 的失效模式：卡上 LUT 换了内容、ph_menu 里登记的指纹没跟着换。    /// 远程通道装包前用同一探针自检，这里证明内置包能过、换一个包字节就过不了。
    #[test]
    fn purity_probe_catches_fingerprint_drift_in_a_package() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("DXO_FILTERS")).unwrap();
        for (path, _, bytes) in BUNDLE {
            if *path == "ph_menu.bin" || path.starts_with("DXO_FILTERS/") {
                fs::write(dir.path().join(path), bytes).unwrap();
            }
        }
        let ok = lut_camera::probe(dir.path()).unwrap();
        assert!(ok.known_firmware, "{:?}", ok.issues);
        assert!(ok.issues.is_empty(), "内置包自检应无问题: {:?}", ok.issues);
        let mut drifted = BUNDLE.iter().find(|b| b.0 == "DXO_FILTERS/lut_gold.bin").unwrap().2.to_vec();
        drifted[0] ^= 0xff;
        fs::write(dir.path().join("DXO_FILTERS/lut_gold.bin"), drifted).unwrap();
        let bad = lut_camera::probe(dir.path()).unwrap();
        assert!(!bad.issues.is_empty(), "换掉包内容后自检必须报警");
    }
}
