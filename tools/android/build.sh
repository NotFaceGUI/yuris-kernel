#!/usr/bin/env bash
# Android so 构建 + APK 打包(一条命令)。
#
# 用法:
#   tools/android/build.sh [abi ...]     # 默认 arm64-v8a x86_64
#   tools/android/build.sh arm64-v8a     # 只打真机
#
# 前置:
#   - Rust 目标已装: rustup target add aarch64-linux-android x86_64-linux-android
#   - ANDROID_HOME / ANDROID_NDK_HOME 指向 SDK / NDK(r27 起)
#   - JDK 17+ 在 JAVA_HOME(AGP 8.13 要求)
#   - FFmpeg 静态库已生成:在 Linux/WSL 里跑 tools/android/build-ffmpeg.sh
#     (Windows 的 NDK 缺 make,不能本机构建;库目录不入库)
#
# 产物:
#   debug   → android/app/build/outputs/apk/debug/app-debug.apk
#   release → android/app/build/outputs/apk/release/app-release.apk
#
# 环境变量(都可选;CI 与本地共用同一份脚本):
#   BUILD_TYPE=debug|release   打哪个构建类型(缺省 debug)
#   YURIS_APK_CHANNEL=standard|tyranor
#                              发布渠道(缺省 standard);
#                              tyranor = 整套壳换包名(含游戏库/配置页)
#   YURIS_SO_ONLY=1            只交叉编译 so 并落到 jniLibs,不跑 gradle
#   GRADLE_FLAGS=...           覆盖传给 gradle 的参数
#                              (缺省 `--offline`;CI 无缓存可传 `--no-daemon` 不带 offline)
#   GRADLE_PROJECT_ARGS=...    追加 -P 参数(如版本号注入、aapt2 覆盖)
#   YURIS_APK_VARIANTS=...     逗号分隔的 APK 变体: universal,arm64-v8a,x86_64
#                              (空 = 旧行为,只出默认 app-release.apk)
#   YURIS_APK_OUT_DIR=...      变体 APK 的存放目录(缺省 target/android-apks);
#                              不能放在 AGP 的 release 输出目录里,下一次 gradle
#                              打包会把它清掉
#   YURIS_KEYSTORE_FILE / YURIS_KEYSTORE_PASSWORD / YURIS_KEY_ALIAS /
#   YURIS_KEY_PASSWORD         发布签名四件套,给 gradle 读(见 app/build.gradle.kts)
#
# 说明:本脚本只做「cargo 交叉编译 → 拷进 jniLibs → gradle 打包」,不含任何
# 游戏数据;数据在验证时用 adb push 到 app 外置私有目录(见 android/README.md)。

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
NDK="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
BUILD_TYPE="${BUILD_TYPE:-debug}"
CHANNEL="${YURIS_APK_CHANNEL:-standard}"
SO_ONLY="${YURIS_SO_ONLY:-0}"

if [[ -z "$SDK" ]]; then
  echo "错误: ANDROID_HOME / ANDROID_SDK_ROOT 未设置" >&2
  exit 2
fi
if [[ -z "$NDK" ]]; then
  # 取 SDK 下最高版本 NDK。
  NDK="$(ls -d "$SDK"/ndk/* 2>/dev/null | sort -V | tail -1 || true)"
fi
if [[ -z "$NDK" || ! -d "$NDK" ]]; then
  echo "错误: 找不到 NDK(设 ANDROID_NDK_HOME,或把 NDK 装进 \$ANDROID_HOME/ndk/)" >&2
  exit 2
fi

case "$BUILD_TYPE" in
  debug|release) ;;
  *)
    echo "错误: BUILD_TYPE 只接受 debug / release,收到: $BUILD_TYPE" >&2
    exit 2
    ;;
esac
case "$CHANNEL" in
  standard|tyranor) ;;
  *)
    echo "错误: YURIS_APK_CHANNEL 只接受 standard / tyranor,收到: $CHANNEL" >&2
    exit 2
    ;;
esac
if [[ "$BUILD_TYPE" == "release" ]]; then
  GRADLE_TASK="assembleRelease"
  APK_PATH="android/app/build/outputs/apk/release/app-release.apk"
else
  GRADLE_TASK="assembleDebug"
  APK_PATH="android/app/build/outputs/apk/debug/app-debug.apk"
fi

HOST_TAG="windows-x86_64"
case "$(uname -s)" in
  Linux*) HOST_TAG="linux-x86_64" ;;
  Darwin*) HOST_TAG="darwin-x86_64" ;;
esac
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/$HOST_TAG/bin"
if [[ ! -d "$TOOLCHAIN" ]]; then
  echo "错误: NDK 工具链不存在: $TOOLCHAIN" >&2
  exit 2
fi

# API 级别与 app/build.gradle.kts 的 minSdk 对齐。
API="${ANDROID_API:-24}"

ABIS=("$@")
if [[ ${#ABIS[@]} -eq 0 ]]; then
  ABIS=(arm64-v8a x86_64)
fi

target_of() {
  case "$1" in
    arm64-v8a) echo "aarch64-linux-android" ;;
    x86_64) echo "x86_64-linux-android" ;;
    *)
      echo "错误: 不支持的 ABI: $1(支持 arm64-v8a / x86_64)" >&2
      return 1
      ;;
  esac
}

clang_of() {
  case "$1" in
    aarch64-linux-android) echo "$TOOLCHAIN/aarch64-linux-android${API}-clang" ;;
    x86_64-linux-android) echo "$TOOLCHAIN/x86_64-linux-android${API}-clang" ;;
  esac
}

# Windows 上 NDK 的 `*-clang` 是 shell 脚本,CreateProcess 无法执行
# (os error 193);Rust 链接器必须用 `.cmd` 包装器。其余平台保持原样。
CC_SUFFIX=""
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) CC_SUFFIX=".cmd" ;;
esac

# 子模块 Serica 的 CMake 构建要靠 NDK 环境变量定位 android.toolchain.cmake；
# 平台 API 与 app minSdk 对齐。libserica.so 由构建脚本写到专用暂存目录。
export ANDROID_NDK_HOME="$NDK"
export ANDROID_NDK_ROOT="$NDK"
export ANDROID_PLATFORM="${ANDROID_PLATFORM:-android-$API}"
SERICA_STAGE_DIR="$REPO_ROOT/target/android-serica"
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) SERICA_STAGE_DIR="$(cygpath -m "$SERICA_STAGE_DIR")" ;;
esac
mkdir -p "$SERICA_STAGE_DIR"
export YURIS_SERICA_STAGE_DIR="$SERICA_STAGE_DIR"

# Windows 上 NDK 的 CMake 工具链需要 Ninja；SDK 自带的 cmake/ninja 加入 PATH，
# 避免落到 Visual Studio 生成器。
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    SDK_CMAKE_BIN="$(ls -d "$SDK"/cmake/*/bin 2>/dev/null | sort -V | tail -1 || true)"
    if [[ -n "$SDK_CMAKE_BIN" ]]; then
      # PATH 里必须是 MSYS 风格路径，带盘符冒号的路径会被拆坏。
      export PATH="$(cygpath -u "$SDK_CMAKE_BIN"):$PATH"
    fi
    export CMAKE_GENERATOR="${CMAKE_GENERATOR:-Ninja}"
    ;;
esac

# 影片软解:FFmpeg 静态库不进仓库,构建 so 前必须已由
# tools/android/build-ffmpeg.sh 生成(在 Linux/WSL 里跑;Windows 的
# NDK 只有 clang,没有 make/nasm)。
FFMPEG_ANDROID_ROOT="${YURIS_FFMPEG_ANDROID_DIR:-$REPO_ROOT/third_party/ffmpeg/android}"
for abi in "${ABIS[@]}"; do
  if [[ ! -f "$FFMPEG_ANDROID_ROOT/$abi/lib/libavcodec.a" ]]; then
    echo "错误: 缺少 $abi 的 FFmpeg 静态库: $FFMPEG_ANDROID_ROOT/$abi/lib/libavcodec.a" >&2
    echo "      先在 Linux/WSL 里跑: tools/android/build-ffmpeg.sh $abi" >&2
    echo "      (或设 YURIS_FFMPEG_ANDROID_DIR 指向已构建的根目录)" >&2
    exit 2
  fi
done

# 缺少 rust 目标时给一句人话,而不是让 cargo 抛 "can't find crate for `core`"。
if command -v rustup >/dev/null 2>&1; then
  installed="$(rustup target list --installed 2>/dev/null || true)"
  for abi in "${ABIS[@]}"; do
    target="$(target_of "$abi")"
    if ! grep -qx "$target" <<<"$installed"; then
      echo "错误: 未安装 Rust 目标 $target;先执行 rustup target add $target" >&2
      exit 2
    fi
  done
fi

# rust-cache 恢复的旧 fingerprint 时间可能比 checkout 新，导致子模块 build.rs
# 改动被 Cargo 误判为 fresh；轻触一下强制重跑 serica-sys 构建脚本（CMake 复
# 用已有构建目录，增量很快）。
touch "$REPO_ROOT/yu-emote/crates/serica-sys/build.rs"

for abi in "${ABIS[@]}"; do
  target="$(target_of "$abi")"
  cc_base="$(clang_of "$target")"
  cc="${cc_base}${CC_SUFFIX}"
  cxx="${cc_base}++${CC_SUFFIX}"
  upper="$(echo "$target" | tr '-' '_')"
  export "CC_${upper}=${cc}"
  export "CXX_${upper}=${cxx}"
  export "AR_${upper}=${TOOLCHAIN}/llvm-ar"
  export "CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER=${cc}"
  printf '==> cargo build %s (%s)\n' "$target" "$abi"
  # cpal 在 Android 上走 oboe(C++ 实现):so 必须链 libc++_shared,否则
  # 运行时 dlopen 报 `cannot locate symbol "__cxa_pure_virtual"`。
  RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-lc++_shared" \
    cargo build -p yu-host-android --release --target "$target" \
      --manifest-path "$REPO_ROOT/Cargo.toml"
done

for abi in "${ABIS[@]}"; do
  target="$(target_of "$abi")"
  dst="$REPO_ROOT/android/app/src/main/jniLibs/$abi"
  mkdir -p "$dst"
  cp "$REPO_ROOT/target/$target/release/libyu_host_android.so" "$dst/"
  # oboe 依赖的动态 C++ 运行库必须随 APK 分发。
  # r28 起 sysroot 挪进 toolchains/llvm/prebuilt/<host>/;两种布局都兼容。
  CPP_SHARED="$NDK/sysroot/usr/lib/$target/libc++_shared.so"
  if [[ ! -f "$CPP_SHARED" ]]; then
    CPP_SHARED="$TOOLCHAIN/../sysroot/usr/lib/$target/libc++_shared.so"
  fi
  cp "$CPP_SHARED" "$dst/"
  # Serica 在 Android 上是共享库(公共 C++ API 跨库共享所有权与异常)，
  # 必须随宿主 so 一起进 jniLibs；serica-sys 构建脚本会先写到该暂存目录。
  SERICA_SO="$SERICA_STAGE_DIR/$abi/libserica.so"
  if [[ ! -f "$SERICA_SO" ]]; then
    echo "错误: 找不到 $abi 的 libserica.so(期望 $SERICA_SO)" >&2
    exit 2
  fi
  cp "$SERICA_SO" "$dst/libserica.so"
  "$TOOLCHAIN/llvm-strip" --strip-unneeded "$dst/libyu_host_android.so"
  "$TOOLCHAIN/llvm-strip" --strip-unneeded "$dst/libserica.so"
  printf '==> %s: yu_host=%s serica=%s\n' "$abi" \
    "$(du -h "$dst/libyu_host_android.so" | cut -f1)" \
    "$(du -h "$dst/libserica.so" | cut -f1)"
done

if [[ "$SO_ONLY" == "1" ]]; then
  echo "==> YURIS_SO_ONLY=1:so 已落到 android/app/src/main/jniLibs,跳过 gradle"
  exit 0
fi

if [[ -z "${JAVA_HOME:-}" ]]; then
  echo "错误: JAVA_HOME 未设置(AGP 8.13 需要 JDK 17+)" >&2
  exit 2
fi

# 离线构建复用 SDK 自带的 aapt2(AGP 默认从 Maven 拉同名制品)。
# 之前这条以绝对路径写死在 gradle.properties 里,CI 上必然失效 —— 改为
# 按 $ANDROID_HOME 探测,只有真的找到才传,联网环境不需要。
GRADLE_ARGS=()
if [[ -n "${GRADLE_PROJECT_ARGS:-}" ]]; then
  # shellcheck disable=SC2206  # 有意按空白切分,调用方负责不要放带空格的值
  GRADLE_ARGS+=(${GRADLE_PROJECT_ARGS})
fi
# 渠道只由本脚本传;调用方在 GRADLE_PROJECT_ARGS 里显式给出时以调用方为准。
if [[ ! " ${GRADLE_ARGS[*]:-} " =~ yurisChannel ]]; then
  GRADLE_ARGS+=("-PyurisChannel=$CHANNEL")
fi
if [[ ! " ${GRADLE_ARGS[*]:-} " =~ aapt2FromMavenOverride ]]; then
  # Windows 上 MSYS 的 glob 会把 `aapt2` 匹配到 `aapt2.exe` 并返回**不带
  # 扩展名**的路径,AGP 拿到后无法执行(`Custom AAPT2 location does not
  # point to an AAPT2 executable`)。所以先找 `.exe`,再退回无扩展名。
  AAPT2="$(ls "$SDK"/build-tools/*/aapt2.exe 2>/dev/null | sort -V | tail -1 || true)"
  if [[ -z "$AAPT2" ]]; then
    AAPT2="$(ls "$SDK"/build-tools/*/aapt2 2>/dev/null | sort -V | tail -1 || true)"
  fi
  if [[ -n "$AAPT2" ]]; then
    GRADLE_ARGS+=("-Pandroid.aapt2FromMavenOverride=${AAPT2}")
  fi
fi

# shellcheck disable=SC2206  # GRADLE_FLAGS 同理:由调用方给短参数列表
GRADLE_OPTS=(${GRADLE_FLAGS---offline})

# 用本地 gradle(不引 wrapper jar);有 wrapper 时优先 wrapper。
gradle_bin=""
if [[ ! -x "$REPO_ROOT/android/gradlew" ]]; then
  gradle_bin="$(command -v gradle || true)"
  if [[ -z "$gradle_bin" ]]; then
    echo "错误: 找不到 gradle(装 Gradle 8.14+ 或生成 wrapper)" >&2
    exit 2
  fi
fi

run_gradle() {
  if [[ -x "$REPO_ROOT/android/gradlew" ]]; then
    (cd "$REPO_ROOT/android" && ./gradlew "${GRADLE_OPTS[@]}" "$@" "$GRADLE_TASK")
  else
    (cd "$REPO_ROOT/android" && "$gradle_bin" "${GRADLE_OPTS[@]}" "$@" "$GRADLE_TASK")
  fi
}

# 发布分发:universal + 每个 ABI 一个瘦包。
# 一次 cargo 交叉编译出两套 so,再用 -PabiFilter 让 AGP 分别打包;
# 每个变体都会重新签名,产出的 APK 证书一致。
if [[ "$CHANNEL" == "tyranor" ]]; then
  # 整套壳渠道与普通包共用同一个构建类型输出路径(app-release.apk),靠落盘名区分。
  APK_BASE="app-tyranor-${BUILD_TYPE}"
else
  APK_BASE="$(basename "$APK_PATH" .apk)"
fi
APK_OUT_DIR="${YURIS_APK_OUT_DIR:-$REPO_ROOT/target/android-apks}"
VARIANTS_RAW="${YURIS_APK_VARIANTS:-}"
if [[ -n "$VARIANTS_RAW" ]]; then
  if [[ -n "${GRADLE_PROJECT_ARGS:-}" && "${GRADLE_PROJECT_ARGS}" == *abiFilter* ]]; then
    echo "错误: YURIS_APK_VARIANTS 与 GRADLE_PROJECT_ARGS 里的 abiFilter 不能同时使用" >&2
    exit 2
  fi
  # 变体 APK 不能留在 AGP 的 release 输出目录:下一次 assembleRelease 会
  # 清掉上一次的产物(只保留当前变体的 app-release.apk)。
  mkdir -p "$APK_OUT_DIR"
  IFS=',' read -ra VARIANTS <<< "$VARIANTS_RAW"
else
  # 旧行为:只跑一次 gradle,产物仍是 app-release.apk / app-debug.apk。
  VARIANTS=("")
fi

for variant in "${VARIANTS[@]}"; do
  variant="$(printf '%s' "$variant" | tr -d '[:space:]')"
  variant_label="${variant:-universal}"
  extra_args=()
  out_name=""

  case "$variant" in
    "")
      ;;
    universal)
      for abi in arm64-v8a x86_64; do
        if [[ ! -f "$REPO_ROOT/android/app/src/main/jniLibs/$abi/libyu_host_android.so" ]]; then
          echo "错误: universal 变体需要 $abi 的 so;请让脚本构建 arm64-v8a x86_64" >&2
          exit 2
        fi
      done
      out_name="${APK_BASE}-universal.apk"
      ;;
    arm64-v8a|x86_64)
      if [[ ! -f "$REPO_ROOT/android/app/src/main/jniLibs/$variant/libyu_host_android.so" ]]; then
        echo "错误: $variant 变体缺少对应 so;请让脚本构建 $variant" >&2
        exit 2
      fi
      extra_args+=("-PabiFilter=$variant")
      out_name="${APK_BASE}-${variant}.apk"
      ;;
    *)
      echo "错误: YURIS_APK_VARIANTS 只支持 universal / arm64-v8a / x86_64,收到: $variant" >&2
      exit 2
      ;;
  esac

  printf '==> gradle %s (%s)\n' "$GRADLE_TASK" "$variant_label"
  run_gradle "${GRADLE_ARGS[@]}" "${extra_args[@]}"

  if [[ ! -f "$REPO_ROOT/$APK_PATH" ]]; then
    echo "错误: gradle 报成功但产物不存在: $APK_PATH" >&2
    exit 1
  fi
  if [[ -n "$out_name" ]]; then
    cp "$REPO_ROOT/$APK_PATH" "$APK_OUT_DIR/$out_name"
    printf '==> %s (%s)\n' "$APK_OUT_DIR/$out_name" "$(du -h "$APK_OUT_DIR/$out_name" | cut -f1)"
  elif [[ "$CHANNEL" != "standard" ]]; then
    # 非标准渠道即使没开变体也落一份带渠道名的副本,避免和普通包互相覆盖。
    mkdir -p "$APK_OUT_DIR"
    cp "$REPO_ROOT/$APK_PATH" "$APK_OUT_DIR/$APK_BASE.apk"
    printf '==> %s (%s)\n' \
      "$APK_OUT_DIR/$APK_BASE.apk" "$(du -h "$APK_OUT_DIR/$APK_BASE.apk" | cut -f1)"
  else
    printf '==> 完成: %s (%s)\n' "$APK_PATH" "$(du -h "$REPO_ROOT/$APK_PATH" | cut -f1)"
  fi
done
