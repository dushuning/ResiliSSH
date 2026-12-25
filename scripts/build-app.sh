#!/usr/bin/env bash
# 构建安装包（.dmg），每种处理器架构各一个：Apple 芯片（arm64）和 Intel（x64）。
#
#   scripts/build-app.sh            # 只构建当前这台机器的架构
#   scripts/build-app.sh all        # 两种架构都构建
#   scripts/build-app.sh arm64 x64  # 指定架构
#
# 为什么不做「通用」安装包：通用包把两种架构的程序各装一份，每个用户都要下载用不到的那一半。
# 分开发布后每个安装包的大小减半。
#
# 为什么不直接用 `tauri build` 生成的 dmg：
# 1. 安装包里的命令行工具 `Contents/MacOS/resiliss` 是指向主程序的符号链接（主程序以这个名字被调用时
#    就是命令行模式，见 src-tauri/src/main.rs），打包器不会生成它，要在 .app 生成后补上；
# 2. 用 lzma 压缩（ULMO）比默认的 zlib 更小。
# 产物在 src-tauri/target/dist/ 下，同时生成每个文件的 SHA-256。
set -euo pipefail

cd "$(dirname "$0")/.."
PRODUCT="ResiliSSH"
CLI_NAME="resiliss"
VERSION="$(node -p "require('./src-tauri/tauri.conf.json').version")"
OUT="src-tauri/target/dist"

# 发布文件名里用的架构名 → Rust 的目标名
target_of() {
  case "$1" in
    arm64) echo aarch64-apple-darwin ;;
    x64) echo x86_64-apple-darwin ;;
    *) echo "未知架构：$1（可用：arm64、x64、all）" >&2; exit 1 ;;
  esac
}

if [[ $# -eq 0 ]]; then
  case "$(uname -m)" in arm64) set -- arm64 ;; *) set -- x64 ;; esac
elif [[ "$1" == all ]]; then
  set -- arm64 x64
fi

mkdir -p "$OUT"
for arch in "$@"; do
  target="$(target_of "$arch")"
  echo "==> $PRODUCT $VERSION · $arch ($target)"
  # 只生成 .app；dmg 在补上链接之后自己打。
  npx tauri build --target "$target" --bundles app

  app="src-tauri/target/$target/release/bundle/macos/$PRODUCT.app"
  [[ -x "$app/Contents/MacOS/$PRODUCT" ]] || { echo "没有找到主程序：$app" >&2; exit 1; }
  # 相对链接：应用被拖到任何位置都仍然指向同目录下的主程序。
  ln -sfn "$PRODUCT" "$app/Contents/MacOS/$CLI_NAME"
  # 链接必须真的能当命令行用，否则宁可在这里失败，也不发布一个命令行工具坏掉的安装包。
  # 目标架构与本机不同时（在 Apple 芯片上构建 Intel 版）经由系统的转译运行。
  "$app/Contents/MacOS/$CLI_NAME" --help >/dev/null

  # dmg 里放应用和一个指向「应用程序」文件夹的链接，打开后拖过去即可安装。
  staging="$(mktemp -d)"
  cp -R "$app" "$staging/"
  ln -s /Applications "$staging/Applications"
  dmg="$OUT/${PRODUCT}_${VERSION}_${arch}.dmg"
  rm -f "$dmg"
  hdiutil create -quiet -volname "$PRODUCT" -srcfolder "$staging" -format ULMO "$dmg"
  rm -rf "$staging"
  echo "    $(du -h "$dmg" | cut -f1)  $dmg"
done

(cd "$OUT" && shasum -a 256 "${PRODUCT}_${VERSION}"_*.dmg | tee "${PRODUCT}_${VERSION}_SHA256.txt")
