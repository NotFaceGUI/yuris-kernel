//! `yu-host-android` · Android 宿主 JNI 薄壳。
//!
//! 平台中立的会话核心在 `yu-host-mobile`(init/tick/frame/input/dialog/
//! lifecycle);本 crate 只保留 JNI 导出与 Android 原生窗口 `Presenter`。

#![deny(unsafe_code)]
#![allow(clippy::result_large_err)]

use std::path::PathBuf;

#[cfg(target_os = "android")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod present;
pub use yu_host_mobile::*;
pub use yu_host_mobile::logging;
pub use yu_host_mobile::present_blit;
pub use yu_host_mobile::sound;

mod jni_entry {
    #![allow(unsafe_code)]

    use super::*;
    use jni::objects::{JClass, JIntArray, JString};
    use jni::sys::{jboolean, jint, jlong};
    use jni::JNIEnv;

    /// 把 Rust 字符串交给 Java(分配失败时给空串,调用方按返回值判错)。
    fn to_jstring<'local>(env: &mut JNIEnv<'local>, text: impl AsRef<str>) -> JString<'local> {
        match env.new_string(text.as_ref()) {
            Ok(value) => value,
            Err(_) => env
                .new_string("")
                .expect("allocating an empty Java string must succeed"),
        }
    }

    /// 读取一个 Java 字符串参数;失败返回中文错误(调用方转 `ERR: ...`)。
    fn jstring_arg(
        env: &mut JNIEnv<'_>,
        value: &JString<'_>,
        name: &str,
    ) -> Result<String, String> {
        env.get_string(value)
            .map(Into::into)
            .map_err(|error| format!("{name} 无法读取: {error}"))
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeInit<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        data_root: JString<'local>,
        save_root: JString<'local>,
        entry: JString<'local>,
        font_path: JString<'local>,
        font_family: JString<'local>,
    ) -> JString<'local> {
        let data_root: String = match env.get_string(&data_root) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("dataRoot 无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let save_root: String = match env.get_string(&save_root) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("saveRoot 无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let entry: String = match env.get_string(&entry) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("entry 无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let entry = if entry.trim().is_empty() {
            "SYSTEM_START".to_string()
        } else {
            entry
        };
        // 用户在配置界面选的字体(空 = 不指定)。读不到就显式失败,不静默忽略。
        let font_path: String = match env.get_string(&font_path) {
            Ok(text) => text.into(),
            Err(_) => String::new(),
        };
        let extra_fonts = if font_path.trim().is_empty() {
            Vec::new()
        } else {
            match std::fs::read(&font_path) {
                Ok(bytes) => vec![bytes],
                Err(error) => {
                    let message = format!("字体读取失败 {font_path}: {error}");
                    set_error(message.clone());
                    return to_jstring(&mut env, format!("ERR: {message}"));
                }
            }
        };

        // 用户在下拉里选的字体族(空 = 不强制,走引擎默认回退表)。
        let font_family: String = match env.get_string(&font_family) {
            Ok(text) => text.into(),
            Err(_) => String::new(),
        };
        let font_family = if font_family.trim().is_empty() {
            None
        } else {
            Some(font_family)
        };

        match init_session_with_fonts(
            PathBuf::from(&data_root),
            PathBuf::from(&save_root),
            entry,
            extra_fonts,
            font_family,
        ) {
            Ok(summary) => {
                clear_error();
                to_jstring(&mut env, summary)
            }
            Err(message) => {
                set_error(message.clone());
                to_jstring(&mut env, format!("ERR: {message}"))
            }
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeTick<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> jint {
        tick() as jint
    }

    /// 从游戏根目录的 exe 资源里取窗口图标(`RT_GROUP_ICON` / `RT_ICON`)。
    ///
    /// 返回 `[width, height, ARGB_8888...]`;空数组 = 没有可解图标。
    /// 读取上限 64 MiB,且会扫根目录下所有 exe(按大小降序)—— **不要**
    /// 在 UI 线程调用,扫描/解码放后台线程。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeGameIcon<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        root: JString<'local>,
    ) -> JIntArray<'local> {
        let Ok(root) = env.get_string(&root) else {
            return JIntArray::default();
        };
        let path = PathBuf::from(root.to_string_lossy().into_owned());
        let Some(icon) = yu_engine::identity::load_icon(&path) else {
            return JIntArray::default();
        };
        let width = icon.width as usize;
        let height = icon.height as usize;
        let Some(count) = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_add(2))
        else {
            return JIntArray::default();
        };
        let Ok(count_i32) = jint::try_from(count) else {
            return JIntArray::default();
        };
        let Ok(array) = env.new_int_array(count_i32) else {
            return JIntArray::default();
        };
        let mut pixels = Vec::with_capacity(count);
        pixels.push(icon.width as jint);
        pixels.push(icon.height as jint);
        for rgba in icon.rgba.chunks_exact(4) {
            let a = u32::from(rgba[3]);
            let r = u32::from(rgba[0]);
            let g = u32::from(rgba[1]);
            let b = u32::from(rgba[2]);
            pixels.push(((a << 24) | (r << 16) | (g << 8) | b) as jint);
        }
        if env.set_int_array_region(&array, 0, &pixels).is_err() {
            return JIntArray::default();
        }
        array
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeFrameSize<'local>(
        env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JIntArray<'local> {
        let (width, height) = frame_size();
        let Ok(array) = env.new_int_array(2) else {
            return JIntArray::default();
        };
        let _ = env.set_int_array_region(&array, 0, &[width as jint, height as jint]);
        array
    }

    /// 把当前帧写进调用方给的 `IntArray`(长度必须 ≥ `w*h`)。
    ///
    /// 写入 **ARGB_8888** 打包像素,可直接交给
    /// `Bitmap.createBitmap(pixels, w, h, ARGB_8888)`。
    /// 返回写入的像素数;负值 = 失败。
    ///
    /// 转换缓冲是本线程的 scratch,**跨帧复用容量**:稳态下这条路径零分配
    /// (见 [`fill_argb`])。它只在 CPU 回退路径上调用 —— 零拷贝上屏时
    /// 壳根本不读像素。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeCopyFrame<'local>(
        env: JNIEnv<'local>,
        _class: JClass<'local>,
        out: JIntArray<'local>,
    ) -> jint {
        with_argb_scratch(|scratch| {
            let written = fill_argb(scratch);
            if written == 0 {
                return -1;
            }
            let len = env.get_array_length(&out).unwrap_or(0) as usize;
            if len < written {
                set_error(format!(
                    "nativeCopyFrame 目标数组太小:需要 {written},收到 {len}"
                ));
                return -2;
            }
            match env.set_int_array_region(&out, 0, scratch) {
                Ok(()) => written as jint,
                Err(error) => {
                    set_error(format!("nativeCopyFrame 写入失败: {error}"));
                    -3
                }
            }
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeSetInput<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        button: JString<'local>,
        pressed: jboolean,
    ) -> jint {
        let button: String = match env.get_string(&button) {
            Ok(text) => text.into(),
            Err(_) => return -1,
        };
        set_input(&button, pressed != 0) as jint
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeSetCursor<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
        x: jint,
        y: jint,
    ) -> jint {
        set_cursor(i64::from(x), i64::from(y)) as jint
    }

    /// 从 JSON 配置启动(壳侧推荐入口;与 `yu-cli` 旗标一一对应)。
    ///
    /// 返回 `OK ...` 或 `ERR: ...`。新增能力只加 JSON 键,不改 JNI 签名。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeInitJson<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        json: JString<'local>,
    ) -> JString<'local> {
        let json: String = match env.get_string(&json) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("配置无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        match start_session_json(&json) {
            Ok(summary) => {
                clear_error();
                to_jstring(&mut env, summary)
            }
            Err(message) => {
                set_error(message.clone());
                to_jstring(&mut env, format!("ERR: {message}"))
            }
        }
    }

    /// 初始化 NDK 上下文(JavaVM + Application Context)。
    ///
    /// **必须在任何音频调用之前**由壳调用一次。oboe(cpal 的 Android 后端)
    /// 通过 `ndk-context` 取 JavaVM/Context 来创建 AudioTrack;不初始化就在
    /// 打开音频设备时 panic(`android context was not initialized`,已实测)。
    ///
    /// `context` 传 `applicationContext`(进程级;Activity 销毁后指针不悬垂)。
    /// 它的 Context 能拿到 AudioManager。
    #[cfg(target_os = "android")]
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeInitAndroidContext<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        activity: jni::objects::JObject<'local>,
    ) -> jint {
        let java_vm = env.get_java_vm();
        let Ok(vm) = java_vm else {
            set_error("取 JavaVM 失败");
            return -1;
        };
        let raw_vm = vm.get_java_vm_pointer() as *mut std::ffi::c_void;
        let raw_context = activity.as_raw() as *mut std::ffi::c_void;
        // `initialize_android_context` 内部 `assert!(previous.is_none())` ——
        // 调两次会 panic。配置界面与游戏界面都会调用,所以这里自己去重。
        yu_host_mobile::initialize_android_context(raw_vm, raw_context);
        // 另存一份 **JNI 全局引用**给跨线程/跨调用使用(本地引用出了
        // 本次 JNI 调用即失效,拿原始指针调方法会崩)。优先 Application
        // Context:全局引用会把对象钉住,避免泄漏 Activity。
        {
            let app = env
                .call_method(
                    &activity,
                    "getApplicationContext",
                    "()Landroid/content/Context;",
                    &[],
                )
                .ok()
                .and_then(|value| value.l().ok());
            let global = match app {
                Some(app) => env.new_global_ref(&app).ok(),
                None => env.new_global_ref(&activity).ok(),
            };
            if let Some(global) = global {
                yu_host_mobile::set_android_app_context(global);
            } else {
                log::warn!(target: "yu-android", "[jni] Application Context 全局引用创建失败,跳过 Vulkan 平台探测");
            }
        }
        0
    }

    /// 绑定 Java 的 `Surface` 做零拷贝上屏。
    ///
    /// 必须在 `nativeInitJson` 之后、且 GPU 后端下调用;失败时壳继续用
    /// `nativeCopyFrame` 的 Bitmap 路径(不致命)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeAttachSurface<'local>(
        env: JNIEnv<'local>,
        _class: JClass<'local>,
        surface: jni::objects::JObject<'local>,
    ) -> jint {
        let raw_env = env.get_native_interface();
        let raw_surface = surface.as_raw();
        // SAFETY: `raw_env` 来自当前线程的 JNIEnv;`raw_surface` 是本调用
        // 参数里的 `android.view.Surface`,在调用期间有效。`attach_surface`
        // 内部只在构造期间使用这两个句柄。
        let result = attach_surface(|gpu| unsafe {
            super::present::NativePresenter::from_java_surface(raw_env, raw_surface, gpu)
                .map_err(|error| error.to_string())
        });
        match result {
            Ok(_) => 0,
            Err(message) => {
                set_error(message);
                -1
            }
        }
    }

    /// 窗口尺寸变化(壳在 `surfaceChanged` 里调用)。
    ///
    /// **可在任意线程调用**:`onSurfaceTextureSizeChanged` 跑在 UI 线程,
    /// 而 presenter 在渲染线程的会话里。这里只登记请求,渲染线程在下一帧
    /// 执行(见 [`request_resize`]);旧的直接 `SESSION.with` 在 UI 线程上
    /// 必然拿到空槽 ⇒ 尺寸变更被静默丢弃。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeResizeSurface<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
        width: jint,
        height: jint,
    ) -> jint {
        request_resize(width.max(1) as u32, height.max(1) as u32)
    }
    /// 列出本机可用字体族(换行分隔;空 = 一个都没有)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeListFonts<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        let families = list_font_families();
        to_jstring(&mut env, families.join("
"))
    }

    /// 目录选择器用的数据入口探测,见 [`probe_game_root`]。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeProbeGameRoot<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        path: JString<'local>,
    ) -> JString<'local> {
        let text: String = match env.get_string(&path) {
            Ok(value) => value.into(),
            Err(_) => String::new(),
        };
        to_jstring(&mut env, probe_game_root(&text))
    }

    /// 导出文本/角色表(跨平台 `yu-engine::export`;不启动引擎、不碰渲染线程)。
    ///
    /// - `format`:`translate-json`(只出 `translate.json`:角色 + 正文)或 `csv`;
    /// - `text_codec`:`auto`/`cp932`/`gbk`/`big5`(空 = `auto`);
    /// - `script_key`:显式 8 位十六进制密钥(空 = 自动探测)。
    ///
    /// 返回 `OK: <summary>` / `ERR: ...`。纯文件 IO,可在任意后台线程调用;
    /// 大工程会阻塞数秒,壳侧不要放在 UI 线程。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeExportText<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        data_root: JString<'local>,
        out_dir: JString<'local>,
        format: JString<'local>,
        text_codec: JString<'local>,
        script_key: JString<'local>,
    ) -> JString<'local> {
        let data_root = match jstring_arg(&mut env, &data_root, "dataRoot") {
            Ok(value) => value,
            Err(message) => {
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let out_dir = match jstring_arg(&mut env, &out_dir, "outDir") {
            Ok(value) => value,
            Err(message) => {
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let format_text = jstring_arg(&mut env, &format, "format").unwrap_or_default();
        let text_codec_text =
            jstring_arg(&mut env, &text_codec, "textCodec").unwrap_or_default();
        let script_key_text =
            jstring_arg(&mut env, &script_key, "scriptKey").unwrap_or_default();
        match export_text_to_paths(
            &data_root,
            &out_dir,
            &format_text,
            &text_codec_text,
            &script_key_text,
        ) {
            Ok(summary) => {
                clear_error();
                to_jstring(&mut env, format!("OK: {summary}"))
            }
            Err(message) => {
                set_error(message.clone());
                to_jstring(&mut env, format!("ERR: {message}"))
            }
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeStatus<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        to_jstring(&mut env, status_text())
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeVersion<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        to_jstring(&mut env, version_tag())
    }

    /// 挂起会话(壳 `onPause`):停时钟、静音音频。返回 `0` 成功 / `-1` 未初始化。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeSuspend<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> jint {
        suspend()
    }

    /// 恢复会话(壳 `onResume`)。返回 `0` 成功 / `-1` 未初始化。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeResume<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> jint {
        resume()
    }

    /// 生命周期代号:0 running / 1 finished / 2 exited / 3 exited+restart / -1 未初始化。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeLifecycle<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> jint {
        lifecycle_code()
    }

    /// 销毁会话。**可从任意线程调用**:
    ///
    /// - 会话在本线程(渲染线程自己收尾)⇒ 立即释放,返回 0/-1 表示成败;
    /// - 会话不在本线程(壳在 `onDestroy` 的 UI 线程调用)⇒ 只登记请求
    ///   (见 [`request_shutdown`]),由渲染线程在下一帧执行,返回 0。
    ///
    /// 旧实现无条件走 `shutdown()`,在 UI 线程上必然拿到空槽 ⇒ 返回 -1
    /// 且**会话根本没释放**(退出时全靠线程析构兜底)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeShutdown<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> jint {
        let owns_session = has_session_on_current_thread();
        if owns_session {
            return if shutdown() { 0 } else { -1 };
        }
        request_shutdown()
    }

    /// 消费跨线程销毁请求(挂起空转时壳轮询;返回 `4` = 已释放会话)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeTakeShutdownRequest<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> jint {
        take_shutdown_request()
    }

    /// 当前待回答 DIALOG 的 JSON 契约(空串 = 没有)。
    ///
    /// 快照在每次成功 `nativeTick` 后刷新;**可从任意线程调用**,但要看
    /// 到新对话框必须在 tick 返回之后。字段见 `docs/cross-platform.md`
    /// 的「宿主 UI 契约:DIALOG」。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativePendingDialogs<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> JString<'local> {
        to_jstring(&mut env, pending_dialogs_json())
    }

    /// 启动进度 JSON(壳在 UI 线程轮询,显示 spinner)。
    ///
    /// 契约见 `yu_engine::host_ui::boot_progress_json`:
    /// `{"active":true,"stage":"mount","detail":"挂载游戏数据…"}`。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeBootProgress<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        to_jstring(&mut env, yu_engine::host_ui::boot_progress_json())
    }

    /// 回答一条 DIALOG(可从任意线程调用;渲染线程下一帧应用)。
    ///
    /// 返回 `OK` 或 `ERR: ...`。`ERR` 时壳应**保持对话框打开**(输入文本
    /// 不可映射 CP932、按钮越界、快照里没有该 id 都会走这里)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeAnswerDialog<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'_>,
        id: jlong,
        button: jint,
        text: JString<'local>,
    ) -> JString<'local> {
        if id < 0 || !(0..=255).contains(&button) {
            return to_jstring(
                &mut env,
                format!("ERR: DIALOG#{id} 参数越界(button={button})"),
            );
        }
        let text = if text.is_null() {
            None
        } else {
            match env.get_string(&text) {
                Ok(value) => Some(String::from(value)),
                Err(error) => {
                    return to_jstring(&mut env, format!("ERR: 回答文本无法读取: {error}"));
                }
            }
        };
        match answer_dialog(id as u64, button as u8, text.as_deref()) {
            Ok(()) => to_jstring(&mut env, "OK"),
            Err(message) => to_jstring(&mut env, format!("ERR: {message}")),
        }
    }

    /// 设备外置视频解码能力(JSON;壳的设置页展示用)。
    ///
    /// 由引擎侧 NDK 实测 `AMediaCodec_createDecoderByType` 得出,**与
    /// `movie_backend=external` 实际会尝试的 MIME 表同一份**;硬件/软件
    /// 标记不在这里(NDK 细粒度 API 要 Android 16),由 Java
    /// `MovieCodecProbe` 的 `MediaCodecList` 补足。
    ///
    /// ```json
    /// {"protocol":1,"codecs":[{"mime":"video/avc","decoder":true}, ...]}
    /// ```
    #[cfg(target_os = "android")]
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeMovieCodecs<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> JString<'local> {
        let codecs = yu_movie_android::probe_video_codecs();
        let mut json = String::from("{\"protocol\":1,\"codecs\":[");
        for (index, codec) in codecs.iter().enumerate() {
            if index > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"mime\":\"{}\",\"decoder\":{}}}",
                yu_engine::project::json_escape(codec.mime),
                codec.decoder
            ));
        }
        json.push_str("]}");
        to_jstring(&mut env, json)
    }
}
