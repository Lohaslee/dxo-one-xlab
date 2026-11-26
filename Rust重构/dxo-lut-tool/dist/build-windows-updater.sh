#!/usr/bin/env bash
# ============================================================================
# DXO-ONE-XLAB · Windows x64 自动更新产物（Gitee Releases 托管）
# ============================================================================
# 与 build-windows-release.sh 的关系：那条线出「新用户首装包」（不签名更新）；
# 这条线用同一套 NSIS 产物 + createUpdaterArtifacts，额外产出 `.exe.sig` 与平台清单
# 片段。产出的 setup 本身也能当首装包用（同一文件，带签名不影响安装）。
#
# 必须在 Windows x64 + MSVC 原生机运行（本机 Mac 交叉构建不能证明 Windows 可用）。
#
# 用法:
#   UPDATE_NOTES="修复xx" ./dist/build-windows-updater.sh
#
# 产物（dist/release/）:
#   DXO-ONE-XLAB_<ver>_windows-x86_64-setup.exe       → 上传到 Gitee Release（tag v<ver>）
#   DXO-ONE-XLAB_<ver>_windows-x86_64-setup.exe.sig   → 本地留档（签名已写进清单）
#   latest.windows.json                                → 与 macOS 片段合并成 updater/latest.json
#
# 前置（只需一次）:
#   ~/.tauri/dxo-one-xlab.key 与 App 更新共用（也可用 TAURI_SIGNING_PRIVATE_KEY 指定路径/内容）
#
# 环境变量:
#   GITEE_REPO                  owner/repo，默认 Lohaslee/dxo-one-xlab
#   UPDATE_NOTES                更新说明（写进清单片段）
#   TAURI_WINDOWS_CERT_THUMBPRINT  有 Authenticode 证书时填指纹；无则保持未签名
#   UPDATER_UNSIGNED=1          无签名模式（CI 用）：不要求私钥、不产 .sig 与片段，
#                               只证明 Windows 机能编出 -setup.exe；产物需回到本机
#                               用 dist/sign-windows-updater.sh 补签名并生成片段
# ============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
APP_DIR="$PROJECT_DIR/dxo-app"
OUT_DIR="$SCRIPT_DIR/release"
TAURI_CLI_VERSION="${TAURI_CLI_VERSION:-2.12.6}"

VERSION="$(grep -m1 '^version' "$APP_DIR/Cargo.toml" | sed -E 's/.*"(.*)".*/\1/')"
CONF_VERSION="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1], encoding="utf-8"))["version"])' "$APP_DIR/tauri.conf.json")"
[ "$VERSION" = "$CONF_VERSION" ] || { echo "版本不一致: Cargo.toml=$VERSION tauri.conf.json=$CONF_VERSION"; exit 1; }

GITEE_REPO="${GITEE_REPO:-Lohaslee/dxo-one-xlab}"
TAG="v${VERSION}"
UPDATE_NOTES="${UPDATE_NOTES:-}"
ASSET="DXO-ONE-XLAB_${VERSION}_windows-x86_64-setup.exe"
ASSET_URL="https://gitee.com/${GITEE_REPO}/releases/download/${TAG}/${ASSET}"

case "$(uname -s)" in
  Windows_NT|MINGW*|MSYS*|CYGWIN*) ;;
  *) echo "本脚本必须在 Windows 上运行（当前 $(uname -s)）"; exit 1 ;;
esac
rustc -vV | grep -q 'host: x86_64-pc-windows-msvc' || { echo "Rust host 不是 x86_64-pc-windows-msvc"; exit 1; }

UNSIGNED="${UPDATER_UNSIGNED:-0}"
case "$UNSIGNED" in 0|1) ;; *) echo "UPDATER_UNSIGNED 只能是 0 或 1: $UNSIGNED"; exit 1 ;; esac

if [ "$UNSIGNED" = "1" ]; then
  echo "CI 无签名模式：不要求私钥，createUpdaterArtifacts=false"
  echo "  产物回到本机后用 dist/sign-windows-updater.sh 签名并生成 latest.windows.json"
else
  KEY="${TAURI_SIGNING_PRIVATE_KEY:-${TAURI_SIGNING_PRIVATE_KEY_PATH:-$HOME/.tauri/dxo-one-xlab.key}}"
  if [ ! -f "$KEY" ]; then
    echo "❌ 找不到签名私钥：$KEY"
    echo "   可用 TAURI_SIGNING_PRIVATE_KEY 指向同一把钥匙（与 macOS 更新共用）"
    echo "   CI 上无钥匙请设 UPDATER_UNSIGNED=1"
    exit 1
  fi
  export TAURI_SIGNING_PRIVATE_KEY="$KEY"
fi

echo "[1/4] 编译 + NSIS 打包 version=$VERSION"
export RUSTFLAGS="--remap-path-prefix=${USERPROFILE:-$HOME}=/user${RUSTFLAGS:+ $RUSTFLAGS}"
# 放在 tauri.conf.json 同目录：bundle.icon 等相对路径按「配置文件所在目录」解析，
# 放 /tmp 会让 Windows 图标找不到。
MERGED_CONF="$APP_DIR/dxo-build.windows-updater.json"
trap 'rm -f "$MERGED_CONF"' EXIT
python3 - "$APP_DIR/tauri.conf.json" "$MERGED_CONF" "${TAURI_WINDOWS_CERT_THUMBPRINT:-}" "$UNSIGNED" <<'PY'
import json, sys
src, dst, thumb, unsigned = sys.argv[1:5]
conf = json.load(open(src, encoding="utf-8"))
b = conf.setdefault("bundle", {})
b["targets"] = ["nsis"]
# NSIS 模板对 /UPDATE 的处理与 createUpdaterArtifacts 无关；该开关只负责产 .sig。
# 无钥匙的 CI 关掉它，产物回到本机再补签名。
b["createUpdaterArtifacts"] = unsigned != "1"
b["icon"] = ["icons/icon.ico", "icons/icon.png"]
win = b.setdefault("windows", {})
# per-user 安装：更新时不需要管理员，与 updater 的 passive 模式配套
win.setdefault("nsis", {})["installMode"] = "currentUser"
if thumb:
    win.update({"certificateThumbprint": thumb, "digestAlgorithm": "sha256",
                "timestampUrl": "http://timestamp.digicert.com"})
json.dump(conf, open(dst, "w", encoding="utf-8"), indent=2)
PY
( cd "$APP_DIR" && npx --yes "@tauri-apps/cli@$TAURI_CLI_VERSION" build --bundles nsis \
    --config "$(basename "$MERGED_CONF")" )
rm -f "$MERGED_CONF"

SRC_DIR="$PROJECT_DIR/target/release/bundle/nsis"
SRC_EXE="$(ls -1 "$SRC_DIR"/*-setup.exe 2>/dev/null | head -1 || true)"
[ -n "$SRC_EXE" ] || { echo "❌ 未生成安装包（$SRC_DIR 缺 -setup.exe）"; exit 1; }
if [ "$UNSIGNED" = "0" ]; then
  [ -f "$SRC_EXE.sig" ] || { echo "❌ 未生成更新签名（缺 $SRC_EXE.sig）"; exit 1; }
fi

if [ "$UNSIGNED" = "1" ]; then
  echo "[2/4] 校验版本"
else
  echo "[2/4] 校验版本与更新签名"
fi
WIN_EXE="$(cygpath -w "$SRC_EXE")"
FILEVER="$(powershell.exe -NoProfile -Command "(Get-Item -LiteralPath '$WIN_EXE').VersionInfo.FileVersion" | tr -d '\r')"
case "$FILEVER" in
  "$VERSION"|"$VERSION".*) echo "  FileVersion: $FILEVER" ;;
  *) echo "❌ 安装包 FileVersion=$FILEVER 与 $VERSION 不符"; exit 1 ;;
esac
if [ "$UNSIGNED" = "1" ]; then
  echo "  跳过更新签名（CI 无签名模式）"
else
python3 - "$SRC_EXE.sig" <<'PY'
import base64, sys
text = open(sys.argv[1], encoding="utf-8").read().strip()
assert text, "签名文件为空"
body = base64.b64decode(text, validate=True).decode("utf-8", "replace")
for marker in ("untrusted comment:", "trusted comment:"):
    assert marker in body, f"签名缺少 {marker}"
print("  更新签名: minisign OK")
PY
fi
if [ -n "${TAURI_WINDOWS_CERT_THUMBPRINT:-}" ]; then
  STATUS="$(powershell.exe -NoProfile -Command "Get-AuthenticodeSignature -LiteralPath '$WIN_EXE' | Select-Object -ExpandProperty Status" | tr -d '\r')"
  [ "$STATUS" = "Valid" ] || { echo "已提供证书指纹但 Authenticode 状态为「$STATUS」"; exit 1; }
  echo "  Authenticode: Valid"
fi

echo "[3/4] 归档 $OUT_DIR/$ASSET"
mkdir -p "$OUT_DIR"
cp -f "$SRC_EXE" "$OUT_DIR/$ASSET"
if [ "$UNSIGNED" = "0" ]; then
  cp -f "$SRC_EXE.sig" "$OUT_DIR/$ASSET.sig"
fi

if [ "$UNSIGNED" = "1" ]; then
  echo "[4/4] 跳过清单片段（无签名产物不能写 latest.windows.json）"
  echo
  echo "CI 产物已就绪，回到本机执行："
  echo "  DXO_UPDATER_EXE=\"$OUT_DIR/$ASSET\" ./dist/sign-windows-updater.sh \"<更新说明>\""
  echo "  该脚本会用本机私钥签名、用 tauri.conf.json 公钥验证，再生成 latest.windows.json"
  exit 0
fi

echo "[4/4] 写本平台清单片段 latest.windows.json"
python3 - "$OUT_DIR/$ASSET.sig" "$OUT_DIR/latest.windows.json" "$VERSION" "$ASSET_URL" "$UPDATE_NOTES" <<'PY'
import datetime, json, sys
sig_path, out, version, url, notes = sys.argv[1:6]
doc = {
    "version": version,
    "notes": notes,
    "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
    "platforms": {"windows-x86_64": {"signature": open(sig_path, encoding="utf-8").read().strip(), "url": url}},
}
open(out, "w", encoding="utf-8").write(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
print(json.dumps(doc, ensure_ascii=False, indent=2))
PY

echo
echo "下一步（缺一不可）："
echo "  1) Gitee → Releases → 新建标签 $TAG → 上传 dist/release/$ASSET（.sig 不用传）"
echo "  2) 合并清单（macOS 同时发版就把两个片段一起传）："
echo "     python3 dist/merge-latest.py dist/release/latest.darwin.json dist/release/latest.windows.json"
echo "     产物写入仓库 updater/latest.json（main 分支），合并时校验版本/签名/URL"
echo "  注意：未签名 exe 仍会触发 SmartScreen；WebView2 缺失的机器首装需联网下载运行时。"
