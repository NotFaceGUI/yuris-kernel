//! 引擎装配:boot、帧循环、输入、重启、渲染。
//!
//! 所有宿主(`yu-cli` headless / `--mode desktop`、未来 wasm 与 Android)共用
//! 这一份装配;平台设备(音频输出)经 [`AudioOut`] 端口注入,默认 `None`
//! = headless 静音。

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::host_paths::{HostPathOverrides, PlatformHome as HostPlatformHome};
/// 本帧是否存在可上屏像素(逐 pass 预测;组离屏为空时其 Group op 不算)。
///
/// 语义与旧 tests-only soft 参考一致:Snapshot/None 基面不算直接可绘制
/// (它们需由已完成的命令时刻表面参与,首帧素材未到时 until_visible 不应
/// 提前结束)。该判定由 tests-only 参考迁入产品核心。
fn frame_has_drawable_output(frame: &CompositorFrame) -> bool {
    if frame.text_layout.is_some() {
        return true;
    }
    fn layer_drawable(
        layer: &yu_gfx::Layer,
        offscreens: &BTreeMap<LayerId, bool>,
    ) -> bool {
        if !layer.visible || !layer.parts.is_empty() {
            return false;
        }
        match &layer.texture {
            TextureRef::Asset(_) | TextureRef::Movie { .. } | TextureRef::SolidBlack1x1 => true,
            TextureRef::Offscreen(id) => offscreens.get(id).copied().unwrap_or(false),
            TextureRef::Snapshot(_) | TextureRef::None => false,
        }
    }
    let op_drawable = |op: &Op, offscreens: &BTreeMap<LayerId, bool>| match op {
        Op::Layer(layer) => {
            matches!(op.status(), yu_gfx::OpStatus::Executable)
                && layer_drawable(layer, offscreens)
        }
        Op::Group(group) => {
            matches!(op.status(), yu_gfx::OpStatus::Executable)
                && group.layer.visible
                && group.layer.parts.is_empty()
                && offscreens.get(&group.offscreen).copied().unwrap_or(false)
        }
        Op::Transition(transition) => {
            matches!(op.status(), yu_gfx::OpStatus::Executable)
                && transition.layer.visible
                && transition.layer.parts.is_empty()
                && matches!(
                    transition.from,
                    TextureRef::Asset(_)
                        | TextureRef::SolidBlack1x1
                        | TextureRef::Movie { .. }
                )
        }
    };
    let mut offscreen_drawable: BTreeMap<LayerId, bool> = BTreeMap::new();
    for pass in &frame.passes {
        match &pass.target {
            PassTarget::Offscreen(id) => {
                let drawable = pass
                    .ops
                    .iter()
                    .any(|op| op_drawable(op, &offscreen_drawable));
                offscreen_drawable.insert(id.clone(), drawable);
            }
            PassTarget::Screen => {
                if pass
                    .ops
                    .iter()
                    .any(|op| op_drawable(op, &offscreen_drawable))
                {
                    return true;
                }
            }
            PassTarget::Texture(_) => {}
        }
    }
    false
}
#[cfg(feature = "backend-wgpu")]
use yu_backend_wgpu::{DeviceOptions, GpuBackend, WgpuRenderer};
#[cfg(feature = "backend-wgpu")]
pub use yu_backend_wgpu::DirectRenderTarget;
use yu_gfx::{
    json, probe_order_from_codes, probe_order_from_codes_v500, CompositorFrame, GfxConfig,
    GfxHost, GfxState, ImageFormat, LayerId, Op, PassTarget, SizeU32, TextureRef, TextureSampler,
    Viewport,
};
use yu_render_core::{png, RenderPhases, RenderReport, Surface, TextureStore};
use yu_rt::input::{InputFrame, InputTimeline};
use yu_rt::{BootConfig, HostClock, Vm};
use yu_save::NativeSaveFs;
use yu_save::{SaveHost, SaveState};
use crate::ports::{AssetSourceHandle, ClockHandle, PlatformHandle};
use yu_sound::{SoundHost, SoundLoader, SoundState};

use crate::project::{Project, CODEC};
use crate::{CliResult, Failure};
use yu_vfs::ChecksumPolicy;

/// 宿主与 CLI 共用的影片后端设置(定义在 `yu-rt::event`,与 `MovieHost` 同处)。
pub use yu_rt::event::{MovieBackend, MovieHostFactory};

/// 平台音频出口(L1 端口,)。
///
/// 混音仍在 `yu-sound`(`SoundState::render_and_advance`,逐样本一致);
/// 本端口只负责「PCM 送到哪个设备」(桌面 cpal;headless/用例不注入)。
/// 回调线程是声音时钟(实现方在 attach 时启用外部时钟模式)。
///
/// 不要求 `Send`:`Engine` 自身含 `Rc`(非 Send),端口随引擎留在宿主线;
/// cpal 的 `Stream` 在部分平台刻意 `!Send`,同一线程持有正符合其契约。
pub trait AudioOut {
    /// 换入新的声音状态(restart 后由引擎重挂)。
    fn attach(&mut self, state: Arc<Mutex<SoundState>>);
    /// 静音(restart 的 boot 期间)。
    fn detach(&mut self);
    /// 设备侧尚未播完的音频时长(毫秒;0 = 未知/直出)。
    ///
    /// 音画同步用它算"此刻可听的音频位置":音频是主时钟,画面跟随
    /// (ffplay/mpv 模型,见 `docs/divergences/DIV-AND-004-movie-av-sync.md`)。
    fn latency_ms(&self) -> u32 {
        0
    }
}

/// 实时逻辑时钟:墙钟毫秒、单调、默认**不丢时间**。
///
/// 脚本的时间语义是官方 `@_OS_TIME(1)`(启动以来的毫秒):淡出/补间按
/// `now - t0` 推进(ERIS `es.CGFADEEXEC` pc460/471/472:`@8 = @_OS_TIME(1)`
/// → `@: = 256 * (now - @8) / 时长`;sprite 补间同型)。因此实时路径必须喂
/// **真实流逝的毫秒**;任何“单帧上限”都会把超出部分永久丢弃,让整场动画
/// 慢于真实时间——2026-10-24 实测:2 帧上限下 3258 帧里 1260 帧(38.7%)
/// 被截断、累计丢 6.58s。
///
/// 上限只保留为**显式调试开关**(`Engine::set_max_step_ms`),默认 `None`;
/// 一旦启用,丢弃量逐帧计数并由帧报告(`lag_ms`)与诊断呈现,不静默。
struct RealtimeClock {
    /// 上一次 advance 的墙钟时刻。
    last_tick: Instant,
    /// 累计逻辑时间(微秒;按 µs 累计再取整,60Hz 下自然得到 16/17ms 交替)。
    elapsed_us: u64,
    /// 上一次 advance 返回的毫秒值(用于算 delta)。
    last_ms: u32,
    /// 显式调试上限;`None` = 不截断(默认)。
    cap_ms: Option<u32>,
    /// 因显式上限丢弃的累计毫秒。
    dropped_total_ms: u64,
    /// 发生丢弃的帧数。
    dropped_frames: u64,
}

impl RealtimeClock {
    fn new(now: Instant) -> Self {
        Self {
            last_tick: now,
            elapsed_us: 0,
            last_ms: 0,
            cap_ms: None,
            dropped_total_ms: 0,
            dropped_frames: 0,
        }
    }

    /// 推进到 `now`,返回 `(逻辑毫秒, 本帧增量, 本帧丢弃量)`。
    fn advance(&mut self, now: Instant) -> (u32, u32, u32) {
        let mut delta_us = now.saturating_duration_since(self.last_tick).as_micros() as u64;
        self.last_tick = now;
        let mut dropped_us = 0u64;
        if let Some(cap) = self.cap_ms {
            let max_us = u64::from(cap.max(1)) * 1000;
            if delta_us > max_us {
                dropped_us = delta_us - max_us;
                delta_us = max_us;
            }
        }
        self.elapsed_us = self.elapsed_us.saturating_add(delta_us);
        let now_ms = (self.elapsed_us / 1000) as u32;
        let delta_ms = now_ms.saturating_sub(self.last_ms);
        self.last_ms = now_ms;
        let dropped_ms = (dropped_us / 1000) as u32;
        if dropped_ms > 0 {
            self.dropped_total_ms = self.dropped_total_ms.saturating_add(u64::from(dropped_ms));
            self.dropped_frames = self.dropped_frames.saturating_add(1);
        }
        (now_ms, delta_ms, dropped_ms)
    }

    /// 丢弃暂停期间的真实时间,恢复时不快进;时钟值不回退。
    fn reset(&mut self, now: Instant) {
        self.last_tick = now;
    }
}

/// 声音域诊断暂存上限(超出丢前一半;诊断不是无界队列)。
const SOUND_DIAG_CAP: usize = 8192;

/// 渲染后端。
///
/// `Backend::Soft` 已从产品路径删除(软件后端仅保留为
/// tests-only 参考,不进产品依赖树)。`--backend soft` 明确报错。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Wgpu,
}

impl Backend {
    /// 宿主取值 → 后端(仅 `wgpu`,大小写不敏感、允许首尾空白)。
    pub fn parse(value: &str) -> Result<Self, Failure> {
        match value.trim().to_ascii_lowercase().as_str() {
            "wgpu" => Ok(Self::Wgpu),
            "soft" => Err(Failure::usage(
                "--backend soft 已移除:软件后端仅保留为 tests-only 参考,请使用 --backend wgpu",
            )),
            other => Err(Failure::usage(format!(
                "--backend 只接受 wgpu,收到 `{other}`"
            ))),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Backend::Wgpu => "wgpu",
        }
    }

    /// 协议头里的后端码(1=wgpu)。
    pub const fn code(self) -> u8 {
        match self {
            Backend::Wgpu => 1,
        }
    }
}

/// 会话生命周期(跨平台统一;宿主据此决定"收尾并交还控制权")。
///
/// 这是宿主与内核之间的**唯一退出信号面**。以前每个宿主各自读
/// `main_finished()` + `restart_requested()` 两个布尔并自己拼判断,于是
/// Android 壳在发布模式(quiet)下根本看不到退出信号 —— 游戏 `END` 之后
/// 画面停住、声音还在,用户只能按返回键杀进程。
///
/// 现在:内核给出一个枚举,宿主只做一件事 —— [`Lifecycle::is_terminal`]
/// 为真就收尾(关窗 / `finish()` 回 launcher / 释放会话)。任何新平台
/// 照这一个入口写,不必知道 `END`/`RESTART` 的内部细节。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// 正常推进(可继续 tick)。
    Running,
    /// 主任务已经走完,但**没有**收到 `END`(主脚本自然结束)。
    ///
    /// 内核的 `main_finished` 本来就同时覆盖"主脚本走完"与"脚本 `END`"两
    /// 种情形;这里把它们拆开是为了让宿主能区分"脚本明确要求退出进程"
    /// 与"主任务没了,已无内容可推进"。
    ///
    /// 官方 0.495 的进程收尾链只取证到 `END` 分支(`[0x80152c]` + 
    /// `CreateProcessA`,REA 0x403e78);"主脚本走完"之后官方是否立即退出
    /// **未取证**,因此宿主可按需处理(Android 视为可退出:已无内容推进)。
    Finished,
    /// 脚本 `END`:全程序退出。`restart` = 官方 `RESTART` 标志
    /// (官方据此 `CreateProcessA` 重启自身;内核只报告,不自行拉起)。
    Exited { restart: bool },
}

impl Lifecycle {
    /// 是否已到终态(宿主应收尾)。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Lifecycle::Running)
    }

    /// 稳定名(宿主状态串/诊断用)。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Lifecycle::Running => "running",
            Lifecycle::Finished => "finished",
            Lifecycle::Exited { .. } => "exited",
        }
    }

    /// 官方 `RESTART` 标志(`END` 之外恒 `false`)。
    #[must_use]
    pub const fn restart(self) -> bool {
        matches!(self, Lifecycle::Exited { restart: true })
    }

    /// 给宿主进程/壳用的退出码约定:`0` = 继续,`1` = 游戏已结束。
    ///
    /// Android 壳据此让 `nativeTick` 返回 1;桌面/headless 用
    /// [`Lifecycle::is_terminal`] 判断关窗。
    #[must_use]
    pub const fn host_code(self) -> i32 {
        if self.is_terminal() { 1 } else { 0 }
    }
}

/// 存档块压缩层(宿主可显式指定,见 [`EngineOptions::save_codec`])。
///
/// 再导出 `yu_format::yssd::BlockCodec`,让宿主不必额外依赖 `yu-format`。
pub use yu_format::yssd::BlockCodec;

/// 显式装配层字体光栅后端:本机宿主统一选择 `yu-font-freetype`。
///
/// 核心 `yu-render-core` 不再依赖/默认创建任何后端;换后端是编译期
/// 装配选择,不是运行时 fallback。
fn freetype_rasterizer_factory() -> yu_render_core::text::RasterizerFactory {
    Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new()))
}

/// 字体选择(跨平台统一;桌面/Android/serve 同口径)。
///
/// 字体**字节**走 [`EngineOptions::font_bytes`],这里只决定“用哪个 face”:
/// 脚本默认、宿主默认 family、或宿主注入字节里的某个字体文件。
/// [`EngineOptions::font_lock`] 为 true 时退化为“所有 FONT 请求强制到它”。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FontChoice {
    /// 按脚本 `NAME`/`NO`/`BNO` 解析(默认)。
    #[default]
    Script,
    /// 宿主默认 family(系统字体或已注入字体);`font_lock` 时强制。
    Family(String),
    /// 宿主默认使用 `font_bytes[index]` 的第一个 family;`font_lock` 时强制。
    ///
    /// 桌面 `--font <path>` 把文件读成字节后填 `font_bytes` 并选本项;
    /// Android 注入 assets 字体时同样可用,不需要任何路径 API。
    HostFont(usize),
}

/// 数据兼容模式(跨平台宿主参数)。
///
/// 只影响**数据完整性校验**的严格度,不改变 VM/渲染语义:
/// - [`Strict`](Self::Strict):索引负载校验失配 = 启动失败(旧行为);
/// - [`Loose`](Self::Loose):失配只告警,继续读取(第三方补丁包常见);
/// - [`Auto`](Self::Auto)(默认):先严格、失败再宽松重试,哪个能启动
///   就用哪个。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompatMode {
    /// 先按严格模式启动;失败再按宽松模式重试(默认)。
    #[default]
    Auto,
    /// 严格校验:索引失配 = 启动失败。
    Strict,
    /// 宽松校验:索引失配告警后继续(补丁包/改包)。
    Loose,
}

impl CompatMode {
    /// 取值词表(`auto|strict|loose`;CLI/Android JSON 共用,大小写不敏感)。
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "strict" => Ok(Self::Strict),
            "loose" => Ok(Self::Loose),
            other => Err(format!(
                "未知兼容模式 `{other}`(只接受 auto|strict|loose)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Strict => "strict",
            Self::Loose => "loose",
        }
    }

    /// 落到 VFS 层的校验策略;`Auto` 的首轮尝试 = 严格。
    fn checksum_policy(self) -> ChecksumPolicy {
        match self {
            Self::Auto | Self::Strict => ChecksumPolicy::Strict,
            Self::Loose => ChecksumPolicy::Loose,
        }
    }
}

/// 引擎运行参数(全部由宿主给值;内核不猜)。
#[derive(Clone, Debug)]
pub struct EngineOptions {
    pub backend: Backend,
    pub entry: String,
    pub record_events: bool,
    pub fps: u32,
    /// `@_TIME` 的宿主本地时间基准(真实运行宿主启动时读一次;
    /// `None` = 确定性 1970 注入时钟,用例/trace/golden 用)。
    pub local_time: Option<yu_rt::HostLocalTime>,
    pub debug_mode: bool,
    /// Plan IR 开关(默认 true;差分/验收可显式关回旧参考解释器 oracle)。
    pub plan_ir: bool,
    pub screen_color: u32,
    pub dx_mode: u32,
    pub os_sound: bool,
    pub media_readonly: bool,
    /// 存档根重定向。`None` = 工程根下 `save/`(只读观察:
    /// SAVE 刷盘与 FILEACT 落盘一律拒绝,保护语料目录);`Some(dir)` =
    /// 用例/服务注入的可写根(存档域宿主在该目录下允许 FILEACT 落盘;
    /// SAVE 刷盘仍受 DIV-RT-042 契约门禁)。
    pub save_root: Option<std::path::PathBuf>,
    /// `MATH3D` 位置缩放(引擎构建级常量)。
    ///
    /// `None` = 自动识别:扫描工程根官方 exe 的构建指纹(唯一 double 1.28
    /// + 恰好 6 处代码引用;见 [`crate::math3d_scale`]),命中给 1.28,
    /// 否则 1.0。`Some(v)` = 显式覆盖(CLI `--math3d-scale` / JSON
    /// `math3d_scale`)。见 `yu_rt::BootConfig::math3d_position_scale`。
    pub math3d_position_scale: Option<f64>,
    /// 宿主预建的 GPU 上下文(跨平台注入口)。
    ///
    /// `Some` = 直接用(宿主决定底层接口与回退顺序:Android 模拟器的
    /// gfxstream Vulkan 会在 `vkQueueSubmit` 内崩溃,需要由宿主选 GLES);
    /// `None` = 按 [`Self::gpu_backend`]/[`Self::gpu_adapter`] 在引擎内创建。
    #[cfg(feature = "backend-wgpu")]
    pub gpu_context: Option<yu_backend_wgpu::GpuContext>,
    /// 宿主附加字体字节(跨平台注入口,见
    /// [`yu_render_core::TextComposer::add_font_bytes`])。无系统字体的目标
    /// (浏览器)靠它才有字;Android 用它补游戏指定 family。默认空 =
    /// 走平台系统枚举,行为与旧版一致。
    pub font_bytes: Vec<Vec<u8>>,
    /// 启动时预枚举系统字体(桌面/serve 宿主;默认 false = 首次文本绘制
    /// 才懒加载)。`fontdb` 枚举在本机实测 ~130ms,预热可消除“第一次打开
    /// テキスト页签”的停顿;headless 用例不需要。
    pub warm_text: bool,
    /// 是否执行渲染(默认 true)。
    ///
    /// `false` = 完全跳过合成/上屏,只跑 VM 与声音(复用首帧的呈现面)。
    /// 安卓宿主用它做**归因实验**:把上屏链路从时序里摘掉,单独判断卡顿
    /// 是否由渲染抢 CPU 引起。headless 用例必须保持 true。
    pub render: bool,
    /// 桌面/实时呈现:GPU 屏幕纹理直出宿主,跳过每帧整屏 GPU→CPU 读回。
    pub streaming_present: bool,
    /// 渲染/诊断运行参数(预取、缓存预算、文本 GPU、PNG 后端、timing
    /// 开关等)。与 `backend`/`gpu_backend` 一样是**引擎参数**:宿主解析
    /// CLI 旗标或 Android JSON 后给值,渲染层只读字段,不再读环境变量。
    pub tuning: yu_render_core::RenderTuning,
    /// GPU 底层接口(仅 `backend=wgpu` 且宿主未预建上下文时使用)。
    ///
    /// 与 Android `RunConfig.gpu_backend` 同一份取值表
    /// ([`yu_backend_wgpu::GpuBackend`]);默认 `Auto`。
    #[cfg(feature = "backend-wgpu")]
    pub gpu_backend: GpuBackend,
    /// 适配器名称子串(仅 `backend=wgpu` 且宿主未预建上下文时使用)。
    #[cfg(feature = "backend-wgpu")]
    pub gpu_adapter: Option<String>,
    /// 宿主路径系统变量的覆盖(跨平台注入口,见 [`crate::host_paths`])。
    /// `None` 项走平台默认解析;Android 这类没有 `USERPROFILE` 的宿主
    /// 用它把 app 私有目录 / 外置卡目录喂进来。
    pub path_overrides: HostPathOverrides,
    /// 字体选择(跨平台统一入口;与 [`Self::font_bytes`] 配合)。
    pub font: FontChoice,
    /// `--font-lock`:把 [`Self::font`] 变成强制锁(旧行为,诊断用):
    /// 所有脚本 `FONT` 请求都解析到它,游戏内字体选择不生效。
    /// 默认 false = 宿主默认字体语义(游戏内仍可切换)。
    pub font_lock: bool,
    /// 显式脚本密钥(YSTB 分段异或)。`None` = 启动时解析
    /// (`exe` 扫描 → 数据自举 → 默认值,见 [`crate::keys`])。
    pub script_key: Option<[u8; 4]>,
    /// 强制存档块压缩层,覆盖自动判定。`None`(默认)= 先按目标目录既有
    /// `.sd` 学到的层,再按引擎代号(`YSSnp.dll` 在 ⇒ Snappy),最后 zlib。
    /// 给 `Some` 时不再看盘上存档与 DLL —— 用于"全新目录第一次写"这种
    /// 没有真值可依、又需要指定层的情形(`yu-cli run --save-codec`)。
    pub save_codec: Option<yu_format::yssd::BlockCodec>,
    /// 启动期从工程根 exe 抽取窗口图标(桌面宿主用;默认 false = 不读)。
    /// 图标是宿主资源,headless/用例不付出这次文件读取。
    pub with_icon: bool,
    /// 文本编码路线(跨平台统一入口)。默认 `Auto`(按产物识别)。
    pub patch: crate::patch::PatchSelection,
    /// 运行时翻译文件(`translate.json`)。`None` = 零行为变化。
    ///
    /// 文件内的条目按 `(script_id, pc)` / `(file, line, seq)` /
    /// `GOSUB` 参数坐标替换;文件外文本保持原样。译文按当前补丁显示
    /// codec 编码,CP932 工程自动分配 SJIS 隧道码。
    pub translate: Option<std::path::PathBuf>,
    /// 全屏影片解码后端(跨平台设置,见
    /// [`yu_rt::event::MovieBackend`])。默认 `Auto`:有宿主注入的外置
    /// 后端就优先用,`open` 失败回退内置 pl_mpeg;`Builtin` 只用内置;
    /// `External` 只用外置且不静默回退。
    pub movie_backend: yu_rt::event::MovieBackend,
    /// 宿主注入的外置影片后端工厂(跨平台注入口)。
    ///
    /// `Some` 时由[`crate::movie::build_movie_host`]在 boot 时创建一个
    /// 实例;`None` = 本宿主没有外置解码能力(桌面当前如此),选择
    /// `External` 时播片会得到明确诊断。工厂必须可克隆,因为
    /// `EngineOptions` 会被宿主与 `Engine::restart` 克隆。
    pub movie_external_factory: Option<yu_rt::event::MovieHostFactory>,
    /// 数据兼容模式(跨平台参数;CLI `--compat-mode`,Android JSON
    /// `compat_mode`)。默认 [`CompatMode::Auto`]:先按严格启动,失败再按
    /// 宽松重试;`Strict` 保留旧行为(索引校验失配 = 启动失败);
    /// `Loose` 容忍第三方补丁包的旧索引哈希(失配告警,继续读取)。
    pub compat: CompatMode,
    /// E-mote PSB body key。`None` = 读 `YURIS_EMOTE_KEY`;两者都没有
    /// 只影响加密 PSB(明文模型仍可装载)。绝不硬编码游戏 key。
    pub emote_key: Option<u32>,
    /// L1 时钟端口(实时 tick;`None` = 系统单调时钟)。
    pub clock: Option<ClockHandle>,
    /// L1 存档文件系统端口(`SaveState::with_fs`;`None` = 原生 `std::fs`)。
    pub save_fs: Option<yu_save::SaveFsHandle>,
    /// L1 资产来源端口(宿主覆写;`None` = 工程 VFS)。
    pub asset_source: Option<AssetSourceHandle>,
    /// L1 平台服务端口(`FILEINFO` 文件系统查询 / 文件关联;`None` = 原生)。
    pub platform: Option<PlatformHandle>,
}

fn default_backend() -> Backend {
    Backend::Wgpu
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            render: true,
            streaming_present: false,
            tuning: yu_render_core::RenderTuning::default(),
            #[cfg(feature = "backend-wgpu")]
            gpu_backend: GpuBackend::Auto,
            #[cfg(feature = "backend-wgpu")]
            gpu_adapter: None,
            backend: default_backend(),
            entry: "SYSTEM_START".to_string(),
            record_events: false,
            fps: 60,
            local_time: None,
            debug_mode: false,
            plan_ir: true,
            screen_color: 32,
            dx_mode: 0,
            os_sound: true,
            media_readonly: false,
            save_root: None,
            math3d_position_scale: None,
            #[cfg(feature = "backend-wgpu")]
            gpu_context: None,
            font_bytes: Vec::new(),
            warm_text: false,
            path_overrides: HostPathOverrides::default(),
            font: FontChoice::Script,
            font_lock: false,
            script_key: None,
            save_codec: None,
            with_icon: false,
            patch: crate::patch::PatchSelection::default(),
            translate: None,
            movie_backend: yu_rt::event::MovieBackend::Auto,
            movie_external_factory: None,
            compat: CompatMode::Auto,
            emote_key: None,
            clock: None,
            save_fs: None,
            asset_source: None,
            platform: None,
        }
    }
}

impl EngineOptions {
    pub fn frame_ms(&self) -> u32 {
        match 1000u32.checked_div(self.fps) {
            Some(value) => value.max(1),
            None => 16,
        }
    }
}

/// 一帧报告(与 wasm 呈现端浮层同字段)。
#[derive(Clone, Debug, PartialEq)]
pub struct FrameReport {
    pub frame: u64,
    pub ops: u32,
    pub skipped: u32,
    pub executed: u32,
    pub passes: u32,
    pub layers: u32,
    /// 后端实际逐层规划/同步的层数(wgpu 按 active 子集)。
    pub active_layers: u32,
    pub visible: u32,
    pub tick_ms: f64,
    pub render_ms: f64,
    pub ms: f64,
    pub drawable: bool,
    /// 本帧脚本可见的逻辑时钟(`@_OS_TIME(1)` 的毫秒;headless 固定步长)。
    pub clock_ms: u32,
    /// 本帧被显式 `max_step` 上限丢弃的墙钟毫秒(默认 0 = 未丢)。
    pub lag_ms: u32,
    /// 本帧执行的**脚本命令条数**(`ChainReport::commands_pumped`)。
    ///
    /// `ops` 是**绘制操作**数,和脚本命令量不是一回事:菜单/按钮循环里
    /// `ops` 只有十几个而命令可达十余万条。tick 慢必须先看这个数
    /// (`tick_ms × 1e6 / commands` = 每条命令的纳秒成本)。
    pub commands: u32,
    /// 本帧落在 **tick 线程**的声音解码耗时(毫秒;装载 + 预取)。
    /// 验收口径:任一帧的 tick 增量里解码部分 ≤8ms。
    pub sound_decode_ms: f64,
    /// 本帧全部解码耗时(含音频回调兜底;不占用 tick)。
    pub sound_stream_ms: f64,
    /// 本帧 WAVE/ACM 整段装载次数(OGG 流式恒 0)。
    pub sound_decodes: u32,
    /// 本帧 OGG 流式解出的帧数。
    pub sound_stream_frames: u32,
    /// 本帧需要样本但窗口未覆盖的次数(正常播放为 0)。
    pub sound_underruns: u32,
    /// 本帧定位次数与 >2ms 的慢定位次数(大 START/RESTART 代价)。
    pub sound_seeks: u32,
    pub sound_slow_seeks: u32,
}

impl FrameReport {
    fn empty(frame: u64) -> Self {
        Self {
            frame,
            ops: 0,
            skipped: 0,
            executed: 0,
            passes: 0,
            layers: 0,
            active_layers: 0,
            visible: 0,
            tick_ms: 0.0,
            render_ms: 0.0,
            ms: 0.0,
            drawable: false,
            clock_ms: 0,
            lag_ms: 0,
            commands: 0,
            sound_decode_ms: 0.0,
            sound_stream_ms: 0.0,
            sound_decodes: 0,
            sound_stream_frames: 0,
            sound_underruns: 0,
            sound_seeks: 0,
            sound_slow_seeks: 0,
        }
    }
}

/// 渲染产物(surface + 报告)。
///
/// `surface` 与渲染器内部的后缓冲共享同一份像素(`Arc`);引擎的
/// `last_surface` 也只多持一个引用,不再逐帧 clone 1.9MB 整帧。
pub struct RenderedFrame {
    pub surface: Arc<Surface>,
    pub report: FrameReport,
}

/// 一帧的合成构成摘要(长帧取证;只在宿主索取时计算,不进逐帧热路径)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameOpSummary {
    pub screen_passes: usize,
    pub offscreen_passes: usize,
    pub texture_passes: usize,
    pub layer_ops: usize,
    pub group_ops: usize,
    pub transition_ops: usize,
    pub mask_ops: usize,
    pub copy_ops: usize,
    pub image_ops: usize,
    /// 本帧已发射图像加工按**动作名**聚合(`action → 次数`,降序)。
    ///
    /// 长帧定位用:同一帧里几百条加工到底压在哪个家族(`meido`/`merge2`/
    /// `size`/`transition`…),决定是缩短单条成本还是砍掉无消费者的重放。
    pub image_actions: Vec<(String, usize)>,
    /// 本帧 op 目标层(`LayerId`)按 op 数降序的前 N 项。
    pub top_targets: Vec<(String, usize)>,
    /// **Screen pass 里实际绘制的层**(`层名@alpha`,按出现顺序)。
    ///
    /// 诊断用:过渡缓冲(`SPLBUFa/b*`)只应出现在 `Texture` pass 作为中间
    /// 结果,一旦出现在 Screen pass 就会被直接画到屏幕上 —— 表现为
    /// 「旧姿态的半透明残影叠在新姿态上」。这里把屏幕层的 alpha 一并带出,
    /// 便于一眼看出是「多画了一层」还是「层 alpha 不对」。
    pub screen_layers: Vec<String>,
    /// 本帧图像加工命令摘要(`源→目标 动作`,按命令序)。
    pub image_chain: Vec<String>,
    /// 本帧全部图像加工表面命令明细(`seq`/源→目标/动作/SET/区域/状态)。
    pub image_commands: Vec<String>,
    /// 本帧 `COPY`/`COPY2` 命令摘要(`源→目标 kind`,按命令序)。
    pub copy_chain: Vec<String>,
    /// 参与本帧的**立绘层属性**(`层名 alpha= fill= tex=`)。
    ///
    /// `fill` 是 `CG[FILE=""]` 空壳层 `RECTPAINT*` 后的实色:基图为 1×1 时
    /// `solid_fill_texture` 会把它铺满整层,过渡的 from 若退化成基图就会
    /// 变成**整块纯色**,宏观表现是「画面被提亮一层」。
    pub sprite_layers: Vec<String>,
    /// 本帧的**双纹理过渡链**(`层 from→to fade/t tid mask`)。
    ///
    /// 过渡层不出现在 `screen_layers`(它是 `Op::Transition`,不是
    /// `Op::Layer`)。白色/旧姿态整块残留在屏幕上时,只有这一项能指出
    /// 「哪一层、哪对纹理、mask 是谁、fade 走到哪」。
    pub transition_chain: Vec<String>,
}

/// 等待中的任务(`Scheduler::nodes` 的等待面投影)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingTask {
    pub id: String,
    pub main: bool,
    pub script: u32,
    pub pc: u32,
    pub wait_frames: u32,
    pub deadline_ms: Option<u32>,
    pub text_rest: bool,
    pub enabled: bool,
}

/// 诊断 drain 报告(见 [`Engine::take_diag_report`])。
#[derive(Clone, Debug, Default)]
pub struct DiagReport {
    pub frame: u64,
    /// 等待中的任务(按调度器节点序)。
    pub waiting_tasks: Vec<WaitingTask>,
    /// 未实现命令挂号表(命令名 → 触发次数)。
    pub unimplemented_cmds: Vec<(String, u64)>,
    /// 执行器结束的任务留下的脚本错误。
    pub script_errors: Vec<String>,
    /// 内核诊断(drain:取走即清)。
    pub diags: Vec<yu_log::Diag>,
    pub sound_layers: usize,
    pub save_slots: usize,
    pub save_reservations: usize,
    pub save_calls: u64,
    pub load_calls: u64,
    pub saveend_calls: u64,
    pub fileact_calls: u64,
    /// 声音诊断缓冲被上限截掉的累计条数(显式计数;正常运行为 0)。
    pub sound_diags_dropped: u64,
}

/// gfx 帧诊断的跨帧累计行(`take_frame_diag_totals` 的内部形态)。
struct FrameDiagTotal {
    severity: &'static str,
    total: u64,
    at: Vec<yu_gfx::DiagAt>,
    at_more: u64,
}

/// `sync_movie_audio` 的一 tick 探测结果(借用已结束,可用于打日志)。
struct Probe {
    /// `MOVIE[PLAY]` 当前值。
    playing: bool,
    /// `MOVIE[VOLUME]` 原值(0..256)。
    volume: i64,
    /// 当前影片文件名(`None` = 影片模式但没装载)。
    file: Option<Vec<u8>>,
    /// 后端标签(`android(libav)` / `libav` / `builtin` / `none` …)。
    backend: &'static str,
    /// 后端是否有可用音轨(解码器已开);与「本 tick 有没有样本」无关。
    info: Option<yu_rt::event::MovieAudioInfo>,
    /// 本 tick 交付的 i16 个数。
    samples: usize,
    /// `take_audio` 之后后端报告的已交付音频末端 PTS(秒)。
    written: Option<f64>,
}

/// 一部影片的混音侧计数差值(相对开播时的快照)。
struct MovieAudioDelta {
    pushed: u64,
    played: u64,
    dropped: u64,
    underrun: u64,
}

/// 把 gfx 帧诊断(含 S1 位置)转成统一格式的 `Diag`,供控制台/汇总与
/// 桌面面板同源消费(yu-cli 与 host-desktop 共用,不经 yu-cli 中转)。
pub fn frame_total_to_diag(frame_diag: &yu_gfx::FrameDiag) -> yu_log::Diag {
    let severity =
        yu_log::Severity::parse_str(frame_diag.severity).unwrap_or(yu_log::Severity::Recoverable);
    let where_ = match frame_diag.at.first() {
        Some(at) => yu_log::Loc::script(at.script.clone(), None, at.pc, at.cmd.clone()),
        None => yu_log::Loc::None,
    };
    let detail = if frame_diag.command.is_empty() {
        frame_diag.detail.clone()
    } else {
        format!("{}: {}", frame_diag.command, frame_diag.detail)
    };
    yu_log::Diag::from_fields(yu_log::DiagFields {
        code: std::borrow::Cow::Owned(frame_diag.code.clone()),
        severity,
        boundary: yu_log::Boundary::Domain,
        where_,
        detail,
        causes: Vec::new(),
    })
}

enum Renderer {
    #[cfg(feature = "backend-wgpu")]
    Wgpu { renderer: Box<WgpuRenderer> },
    #[cfg(not(feature = "backend-wgpu"))]
    Unsupported,
}

/// E-mote 每帧外部画面输入。
///
/// `cpu_layers` 把 CPU 合成画面按层注册进 `SurfaceSession`(按 epoch/
/// 版本表面),供命令时刻 COPY/图像/查询读取;wgpu 路径仍直接用 GPU view
/// 呈现(`gpu` 表)。两路都无运行时 soft fallback。
#[derive(Default)]
pub(crate) struct EmoteExternals {
    #[cfg(feature = "backend-wgpu")]
    gpu: yu_backend_wgpu::ExternalTextures,
    cpu_layers: Vec<(yu_gfx::LayerId, u32, u32, Vec<u8>)>,
}

/// 渲染器外部画面输入(E-mote):wgpu 直接采样 view。
enum RenderExternal<'a> {
    #[cfg(feature = "backend-wgpu")]
    Wgpu(&'a yu_backend_wgpu::ExternalTextures),
    #[cfg(not(feature = "backend-wgpu"))]
    _Unsupported(std::marker::PhantomData<&'a ()>),
}

/// `CG[FILE]` 的 `.psb` 探测:gfx 在命令时刻回调,宿主同步建/复用玩家。
#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
struct MountPsbProbe {
    host: Rc<RefCell<yu_emote_host::EmoteHost>>,
    mount: yu_vfs::Mount,
}

#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
impl yu_gfx::PsbProbe for MountPsbProbe {
    fn probe_layer(
        &mut self,
        layer: &yu_gfx::LayerId,
        seq: u64,
        asset: &[u8],
        size: Option<yu_gfx::SizeU32>,
    ) -> Option<yu_gfx::SizeU32> {
        self.host
            .borrow_mut()
            .probe_layer(layer, seq, asset, size, &self.mount)
    }
}

#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
struct KernelEmoteHost {
    host: Rc<RefCell<yu_emote_host::EmoteHost>>,
}

#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
impl yu_rt::event::EmoteHost for KernelEmoteHost {
    fn apply(
        &mut self,
        command: &str,
        args: &[yu_rt::event::NamedArg],
    ) -> Result<(), yu_log::Diag> {
        self.host.borrow_mut().apply(command, args)
    }

    fn query(
        &mut self,
        command: &str,
        args: &[yu_rt::event::NamedArg],
    ) -> Result<yu_rt::value::Value, yu_log::Diag> {
        self.host.borrow_mut().query(command, args)
    }

    fn capability(&self) -> bool {
        self.host.borrow().capability()
    }
}

/// PSB body key 只从配置/`YURIS_EMOTE_KEY` 取(十进制或 `0x` 十六进制)。
#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
fn emote_key_from_env() -> Option<u32> {
    let raw = std::env::var("YURIS_EMOTE_KEY").ok()?;
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u32>().ok()
    }
}

/// 按后端形态建 E-mote 宿主;失败只记日志(`SYSTEMINFO[EMOTE]` 保持 0)。
#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
fn build_emote_host(
    renderer: &Renderer,
    opts: &EngineOptions,
    viewport: Viewport,
    mut probe_order: Vec<ImageFormat>,
) -> Option<Rc<RefCell<yu_emote_host::EmoteHost>>> {
    // 高位版本(0.500+)的 yscfg 扩展码表没有 Psb;E-mote 探测仍要能按
    // `.psb` 找到无扩展名资产,所以只在本探测链末尾补一项,不改图片解码序。
    if !probe_order.contains(&ImageFormat::Psb) {
        probe_order.push(ImageFormat::Psb);
    }
    let config = yu_emote_host::EmoteConfig {
        screen: [viewport.width.max(1), viewport.height.max(1)],
        key: opts.emote_key.or_else(emote_key_from_env),
        probe_order,
        codec: CODEC,
        dx_mode: opts.dx_mode,
    };
    let created = match renderer {
        #[cfg(feature = "backend-wgpu")]
        Renderer::Wgpu { renderer, .. } => yu_emote_host::EmoteHost::new_gpu(
            renderer.device().clone(),
            renderer.queue().clone(),
            config,
        ),
        #[cfg(not(feature = "backend-wgpu"))]
        Renderer::Unsupported => {
            let _ = config;
            return None;
        }
    };
    match created {
        Ok(host) => {
            log::info!(
                target: "yu-emote",
                "[emote] host ready backend={} key={:?}",
                renderer.backend_name(),
                opts.emote_key
            );
            Some(Rc::new(RefCell::new(host)))
        }
        Err(diag) => {
            log::warn!(
                target: "yu-emote",
                "[emote] host 未启用(SYSTEMINFO[EMOTE]=0): {diag}"
            );
            None
        }
    }
}

/// 把宿主接到 VM 的同步命令面与 gfx 的 `.psb` 探测面。
#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
fn install_emote_host(
    vm: &mut Vm,
    state: &Rc<RefCell<GfxState>>,
    project: &Project,
    host: &Rc<RefCell<yu_emote_host::EmoteHost>>,
) -> bool {
    let mount = match project.mount() {
        Ok(mount) => mount,
        Err(error) => {
            log::warn!(
                target: "yu-emote",
                "[emote] 数据挂载失败,CG[FILE] 无法识别 .psb: {error}"
            );
            return false;
        }
    };
    vm.set_emote_host(Box::new(KernelEmoteHost {
        host: Rc::clone(host),
    }));
    state
        .borrow_mut()
        .set_psb_probe(Box::new(MountPsbProbe {
            host: Rc::clone(host),
            mount,
        }));
    true
}

impl Renderer {
    fn backend_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { .. } => "wgpu",
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => "unsupported",
        }
    }

    /// 丢弃跨帧渲染状态(重启用;DIV-HOST-001)。
    fn reset(&mut self) {
        #[cfg(feature = "backend-wgpu")]
        if let Renderer::Wgpu { renderer } = self {
            renderer.reset();
        }
    }

    /// 命令时刻预热资产(官方 `CG[FILE]` 同步装载):返回 `(资产数, 失败数)`。
    fn preload_assets(&mut self, keys: &[Vec<u8>]) -> (u64, u64) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.preload_assets(keys),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = keys;
                (0, 0)
            }
        }
    }

    /// 该资产 key 是否已有缓存条目(含失败条目)。
    fn asset_cached(&self, key: &[u8]) -> bool {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.asset_cached(key),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = key;
                false
            }
        }
    }

    /// 资产预取(`tuning.prefetch`;默认关):提交后台解码,立即返回。
    fn prefetch_assets(&mut self, keys: &[Vec<u8>]) -> u64 {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.prefetch_assets(keys),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = keys;
                0
            }
        }
    }

    fn prefetch_enabled(&self) -> bool {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.prefetch_enabled(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => false,
        }
    }

    /// 追加宿主字体字节(跨平台注入口,见 [`EngineOptions::font_bytes`])。
    fn add_font_bytes(&mut self, bytes: &[Vec<u8>]) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.text_composer().add_font_bytes(bytes),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = bytes;
            }
        }
    }

    /// 预枚举系统字体(见 [`EngineOptions::warm_text`])。
    pub fn warm_text(&mut self) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.warm_text(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {}
        }
    }

    /// 系统字体源摘要(face 数 + 引擎默认 family 落到的文件)。
    #[must_use]
    pub fn font_summary(&self) -> Option<&str> {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.font_summary(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    /// 当前强制字体 family(`None` = 脚本语义)。
    fn force_font(&self) -> Option<&str> {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.force_font(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    fn set_force_font(&mut self, family: Option<String>) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.set_force_font(family),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = family;
            }
        }
    }

    fn set_default_font(&mut self, family: Option<String>) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => {
                renderer.text_composer().set_default_font(family);
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = family;
            }
        }
    }

    fn host_default_cp932(&mut self) -> Option<Vec<u8>> {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.text_composer().host_default_cp932(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    fn engine_default_names_cp932(&mut self) -> Vec<Vec<u8>> {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.text_composer().engine_default_names_cp932(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => Vec::new(),
        }
    }

    /// 注入显示层隧道表(补丁路线 C)。
    fn set_text_tunnel(&mut self, tunnel: Option<yu_format::text::TunnelTable>) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.text_composer().set_tunnel(tunnel),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = tunnel;
            }
        }
    }

    /// 注入显示层字符映射/整串规则(UIF 等补丁)。
    fn set_text_transform(&mut self, transform: std::sync::Arc<yu_format::text::TextTransform>) {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => {
                renderer.text_composer().set_transform(Some(transform));
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = transform;
            }
        }
    }

    /// 纹理缓存(`MOVIE` 影片帧注入等宿主合成资产用)。
    fn textures_mut(&mut self) -> &mut TextureStore {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.textures_mut(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => panic!("wgpu backend 未启用"),
        }
    }

    /// 宿主提供的字体清单(`FONTINFO[NUM/LANG/NAME NO=]` 的数据源)。
    fn font_families(&mut self) -> Vec<Vec<u8>> {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.text_composer().catalog_cp932(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => Vec::new(),
        }
    }

    fn render(
        &mut self,
        frame: &CompositorFrame,
        externals: Option<&RenderExternal<'_>>,
        streaming_present: bool,
    ) -> Result<(Arc<Surface>, Arc<RenderReport>, Option<(u64, u32, u32)>), Failure> {
        match self {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => {
                let wgpu_externals = match externals {
                    Some(RenderExternal::Wgpu(textures)) => Some(*textures),
                    _ => None,
                };
                let streaming = if streaming_present {
                    renderer.render_frame_streaming_with_externals(frame, wgpu_externals)
                } else {
                    renderer.render_frame_sync_with_externals(frame, wgpu_externals)
                }
                .map_err(|d| Failure::runtime(format!("wgpu 渲染失败: {d}")))?;
                let screen = Some((
                    streaming.screen_id,
                    streaming.screen_width,
                    streaming.screen_height,
                ));
                Ok((streaming.surface, Arc::new(streaming.report), screen))
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                let _ = (frame, externals, streaming_present);
                Err(Failure::usage("本构建未启用 backend-wgpu feature"))
            }
        }
    }
}

/// 引擎启动分段耗时(性能探针/启动摘要;毫秒)。
#[derive(Clone, Copy, Debug, Default)]
pub struct StartupTimings {
    pub boot_tables_ms: f64,
    pub boot_rest_ms: f64,
    pub renderer_create_ms: f64,
    pub gpu_init_ms: f64,
    pub pipelines_ms: f64,
    pub pipeline_prewarm_ms: f64,
    pub font_enum_ms: f64,
    pub warm_text_ms: f64,
    pub engine_new_ms: f64,
}

/// 单 tick 分段耗时(微秒;`tick_split`/`perf_probe` 开启时填充)。
#[derive(Clone, Copy, Debug, Default)]
pub struct TickPhases {
    pub vm_us: u64,
    pub preload_us: u64,
    pub movie_us: u64,
    pub text_us: u64,
    pub gfx_frame_us: u64,
    pub root_compose_us: u64,
    pub prune_us: u64,
    pub build_us: u64,
    pub total_us: u64,
    pub commands: u64,
}

/// 一帧内部渲染去向:离屏(读回/headless/Android)或桌面直出(写入宿主目标)。
enum RenderSink<'a> {
    Offscreen,
    #[cfg(feature = "backend-wgpu")]
    Direct {
        target: &'a yu_backend_wgpu::DirectRenderTarget<'a>,
        encoder: &'a mut wgpu::CommandEncoder,
    },
}

/// `tick_inner` 的结果(直出路径没有 CPU `Surface`)。
struct TickOutcome {
    surface: Option<Arc<Surface>>,
    report: FrameReport,
    direct: bool,
}

/// 引擎实例。重启单元 = `Vm` + `GfxState`;渲染器与纹理缓存保留。
pub struct Engine {
    project: Project,
    opts: EngineOptions,
    /// 游戏身份(游戏名/窗口图标/版本变量;宿主可读,不参与 VM 语义)。
    identity: crate::identity::Identity,
    /// UIF 数据层配置(窗口标题/对话框的 UI 规则;无 = None)。
    uif: Option<crate::uif::UifProfile>,
    vm: Option<Vm>,
    state: Option<Rc<RefCell<GfxState>>>,
    /// E-mote 图层宿主(仅原生目标;失败 = 不可用)。
    #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
    emote: Option<Rc<RefCell<yu_emote_host::EmoteHost>>>,
    /// 自动文本 step 增量游标(已应用步数 / 当前层 / 换页代数)。
    text_applied: usize,
    text_page_seq: u64,
    text_layer_seq: Vec<u8>,
    /// 声音域状态（与 `SoundHost` 共享；用于取走 `snd.*` 诊断）。
    sound: Option<Arc<Mutex<SoundState>>>,
    /// 存档域宿主(事件事实消费,含共享 `SaveState`)。
    save_host: Option<SaveHost>,
    /// 已从声音宿主取走的诊断（`take_sound_diags` 的暂存）。
    sound_diags: Vec<yu_log::Diag>,
    /// 声音诊断缓冲超过 [`SOUND_DIAG_CAP`] 被丢弃的条数(显式计数,
    /// 不静默丢;Q1 自查 a 类)。
    sound_diags_dropped: u64,
    /// 无消费者时被 [`Engine::drain_diags`] 排空的诊断条数(serve 无
    /// `/diag` 订阅者场景;回答「丢了几条」,不再无痕丢弃)。
    drained_diags: u64,
    /// 全程 gfx 帧诊断累计(跨帧聚合;headless 末尾汇总用,Q1 R2)。
    frame_diag_totals: BTreeMap<(String, String, String), FrameDiagTotal>,
    /// 平台音频出口(宿主经 [`Engine::attach_audio`] 注入;`None` = 静音)。
    audio: Option<Box<dyn AudioOut>>,
    /// 影片音频交付缓冲(每 tick 复用,不逐帧分配)。
    movie_audio_buf: Vec<i16>,
    /// 当前影片音频对应的文件名(换片时清空声音域队列;只在变化时存)。
    movie_audio_file: Option<Vec<u8>>,
    /// 本片累计交付的 i16 样本数(`0` = 全程静音,诊断定位用)。
    movie_audio_samples: u64,
    /// 后端已确认本片有可用音轨(即使首块 PCM 还没到)。
    ///
    /// 有音轨但可听 PTS 未就绪时主时钟保持 0,不能退回墙钟让画面先跑。
    movie_audio_track: bool,
    /// 已打印过「音频就绪」自证行(每片一次,不刷屏)。
    movie_audio_born: bool,
    /// 已打过「设备采样率待首次混音回调」的占位行(每片一次)。
    movie_audio_rate_pending: bool,
    /// 影片在播但后端一直没交付音频的 tick 数(到阈值告警一次)。
    movie_audio_silent_ticks: u32,
    /// 影片开始时的声音域计数快照(收尾时取差值,避免跨片累计)。
    movie_audio_stats_base: yu_sound::movie::MovieAudioStats,
    /// 已打印过「一直没收到音频」的告警(每片一次)。
    movie_audio_silent_warned: bool,
    /// 音画同步的可听时钟(ffplay `Clock` 模型:音频设备回调推进读头 PTS,
    /// 两次回调之间按墙钟外推)。
    ///
    /// `(时钟毫秒, 上次更新时的宿主毫秒, 上次音频读头原始可听毫秒)`。
    /// 第三项用于检测设备回调是否推进了读头:推进时重新对齐,未推进时外推。
    movie_clock: Option<(f64, u64, f64)>,
    /// 实时墙钟:`serve`/桌面 `tick_realtime` 用它推进逻辑/声音时间。
    /// 默认不截断(见 [`RealtimeClock`])。
    clock: RealtimeClock,
    /// 上一帧被显式 `max_step` 上限丢弃的毫秒(0 = 未丢;进帧报告 `lag_ms`)。
    last_clock_drop_ms: u32,
    renderer: Renderer,
    /// 上一次真正渲染的三元组(`Surface`, 报告, 屏幕标记)。
    ///
    /// `EngineOptions::render == false` 时逐帧复用它(引用计数克隆,不是
    /// 整帧拷贝),从而在不改 VM 语义的前提下把渲染整条链路摘掉。
    last_render_out: Option<(Arc<Surface>, Arc<RenderReport>, Option<(u64, u32, u32)>)>,
    /// 桌面直出上一帧的 wgpu 外部画面(E-mote;截图按需离屏重绘用)。
    #[cfg(feature = "backend-wgpu")]
    last_wgpu_externals: Option<yu_backend_wgpu::ExternalTextures>,
    /// 是否已有过桌面直出帧(`refresh_screen_surface` 走离屏重绘读回)。
    direct_present: bool,
    viewport: Viewport,
    frame: u64,
    timeline: InputTimeline,
    held: BTreeSet<String>,
    /// 每个按钮“按下将被哪个逻辑帧看到”(防同帧按下+抬起被折叠)。
    pressed_for: std::collections::BTreeMap<String, u64>,
    /// 按下尚未被 tick 消费就收到抬起:延到该 tick 之后再抬。
    deferred_release: BTreeSet<String>,
    /// 单帧脉冲(滚轮一格):只在下一次 tick 的帧上按下。
    pulses: BTreeSet<String>,
    cursor: (i64, i64),
    last_frame: Option<Arc<CompositorFrame>>,
    last_surface: Option<Arc<Surface>>,
    /// `last_surface` 是否为本帧新读回的 CPU 像素(流式呈现下为 false,
    /// 仅显式 `refresh_screen_surface` 后为 true)。
    last_surface_fresh: bool,
    /// 流式呈现的屏幕纹理身份(`(代际, 宽, 高)`;软后端/未渲染过 = None)。
    /// 宿主据此直接采样引擎屏幕纹理呈现,不再走「读回 → 重上传」。
    screen_identity: Option<(u64, u32, u32)>,
    last_report: FrameReport,
    last_render: Option<Arc<RenderReport>>,
    /// 上一帧 `SAVE` 抓帧耗时(毫秒;`tick`/`render` 之外的墙钟)。
    last_capture_ms: f64,
    /// 上一帧 `GfxState::frame()` 合成帧装配耗时(毫秒;含在 `tick_ms` 内)。
    last_frame_build_ms: f64,
    /// 上一 tick 在命令时刻预热资产(`CG[FILE]`)的耗时/数量/失败数。
    last_preload_ms: f64,
    last_preload_assets: u64,
    last_preload_errors: u64,
    tick_history: VecDeque<f64>,
    render_history: VecDeque<f64>,
    boot_ms: f64,
    events_drained: u64,
    /// 主任务已 `END`/走完(宿主据此退出窗口)。
    main_finished: bool,
    /// 最后一次全程序退出的 `RESTART` 标志(官方进程收尾据此重启自身;
    /// 内核只暴露,不自行拉起进程)。
    restart_requested: bool,
    /// 收到过脚本 `END`(= [`Lifecycle::Exited`];与 `main_finished` 区分:
    /// 主脚本自然走完也算 `main_finished`,但不是 `END`)。
    exited: bool,
    /// 宿主已挂起(`Engine::suspend`)。挂起期间不推进真实时钟。
    suspended: bool,
    /// `SAVE[ID]` 图层像素通道(命令时刻从 `SurfaceSession` 读回)。
    capture_bridge: Option<crate::capture::SharedCapture>,
    /// 命令时刻表面会话(`GfxState` → 表面执行/读回;产品像素真值)。
    surface_session: Option<Rc<RefCell<yu_render_core::surface_session::SurfaceSession>>>,
    /// 启动分段耗时。
    startup_timings: StartupTimings,
    /// 上一 tick 分段耗时(探针关闭时保持默认)。
    last_tick_phases: TickPhases,
}

impl Engine {
    /// 运行中开关合成上屏(诊断用;只影响 `tick` 的渲染分支,不改 VM 语义)。
    ///
    /// 用途:长跑取证时先以 `render=false` 快进到目标帧,再只在需要的帧
    /// 打开渲染并落 PNG,避免软后端逐帧上屏的数十倍开销。
    pub fn set_render_enabled(&mut self, enabled: bool) {
        self.opts.render = enabled;
    }

    pub fn new(mut project: Project, mut opts: EngineOptions) -> CliResult<Self> {
        let engine_new_started = Instant::now();
        let boot_started = Instant::now();
        // 翻译模式默认打开系统字体缺字回退:CP932 隧道码解出的汉字不一定
        // 在游戏原字体里,没有回退会画成空白。未翻译模式保持既有调参。
        if opts.translate.is_some() {
            opts.tuning.font_fallback = true;
        }
        // 兼容模式在 boot 前落到工程数据源:`Auto` 先严格启动,失败再按
        // 宽松重试(补丁包旧索引哈希只在严格失败后才被容忍)。
        let requested_compat = opts.compat;
        let (boot_bundle, resolved_compat) = match requested_compat {
            CompatMode::Auto => {
                project.set_checksum_policy(CompatMode::Strict.checksum_policy());
                match boot(&project, &opts) {
                    Ok(bundle) => (bundle, CompatMode::Strict),
                    Err(strict_failure) => {
                        log::warn!(
                            target: "yu-kernel",
                            "[boot] compat-mode=auto: 严格启动失败,改用宽松重试: {strict_failure}"
                        );
                        project.set_checksum_policy(CompatMode::Loose.checksum_policy());
                        match boot(&project, &opts) {
                            Ok(bundle) => (bundle, CompatMode::Loose),
                            Err(loose_failure) => {
                                return Err(Failure::new(
                                    strict_failure.exit,
                                    format!(
                                        "兼容模式 auto:严格与宽松均启动失败\n\
                                         严格: {strict_failure}\n\
                                         宽松: {loose_failure}"
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            mode => {
                project.set_checksum_policy(mode.checksum_policy());
                (boot(&project, &opts)?, mode)
            }
        };
        opts.compat = resolved_compat;
        log::info!(
            target: "yu-kernel",
            "[boot] compat-mode: requested={} resolved={} checksum-policy={:?}",
            requested_compat.as_str(),
            resolved_compat.as_str(),
            project.checksum_policy()
        );
        let BootBundle {
            mut vm,
            state,
            sound,
            save_host,
            viewport,
            probe_order,
            mut capture_bridge,
            identity,
            display,
            patch_font,
            uif,
            font_fallback,
            surface_session,
            vm_boot_ms,
            boot_rest_ms,
        } = boot_bundle;
        // E-mote 资产探测序与渲染器共用同一份工程 yscfg 序;渲染器会
        // 消费 `probe_order`,这里先留一份给宿主。
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        let emote_probe_order = probe_order.clone();
        // 宽松模式的数据容忍必须落到 VM:补丁包(索引校验失配)里的
        // 汉化/重编译脚本可能有过期窗口 `length`,`0x4d` 字面量需按自定界
        // 补读(DIV-RT-068;0.412 汉化样本 `確認済.txt:SYSTEM@1` 实证)。
        vm.set_data_loose(resolved_compat == CompatMode::Loose);
        // 非 CP932 补丁:首帧前打开缺字回退(SDK 日文字体通常缺简体字)。
        if font_fallback {
            opts.tuning.font_fallback = true;
            log::info!(
                target: "yu-font",
                "[patch] 非 CP932 补丁路线:开启逐字形缺字回退"
            );
        }
        // 补丁字体必须在渲染器创建/任何文字绘制前落入字体选择:补丁正文是
        // CP932 载体字,只有随包字体能映射到目标字形。FONTCHANGER 同型 =
        // 强制全部 FONT 请求,不能只设默认(脚本点名字体/`FONT NO` 会绕过)。
        if let Some(font) = patch_font.as_ref() {
            apply_patch_font(&mut opts, font)?;
        }
        // VM opcode 归因是引擎参数(`tuning.vm_profile`;Android 壳以前在
        // 宿主里 set_command_profile,CLI 只能靠环境变量)。采样器每条命令
        // 两次 `Instant::now()`,只在显式开启时运行。
        if opts.tuning.vm_profile {
            vm.set_command_profile(true);
            vm.set_command_profile_sample(1);
            log::warn!(target: "yu-kernel", "[boot] VM opcode profiling ON");
        }
        let boot_ms = boot_started.elapsed().as_secs_f64() * 1000.0;

        let renderer_started = Instant::now();
        let store = TextureStore::new_with_tuning(
            Box::new(project.mount()?),
            CODEC,
            probe_order.clone(),
            opts.tuning,
        );
        let mut renderer = match opts.backend {
            #[cfg(feature = "backend-wgpu")]
            Backend::Wgpu => {
                let wgpu = match &opts.gpu_context {
                    Some(context) => {
                        WgpuRenderer::new_with_context_and_tuning(
                            store,
                            context.clone(),
                            opts.tuning,
                            freetype_rasterizer_factory(),
                        )
                    }
                    None => {
                        let device = device_options(&opts);
                        WgpuRenderer::new_with_options_and_tuning(
                            store,
                            &device,
                            opts.tuning,
                            freetype_rasterizer_factory(),
                        )
                    }
                }
                .map_err(|d| {
                    Failure::runtime(format!(
                        "wgpu 初始化失败: {d};可用 --wgpu-backend/--wgpu-adapter"
                    ))
                })?;
                Renderer::Wgpu { renderer: Box::new(wgpu) }
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Backend::Wgpu => {
                return Err(Failure::usage("本构建未启用 backend-wgpu feature"));
            }
        };
        let (gpu_init_ms, pipelines_ms, pipeline_prewarm_ms) = match &renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => {
                let s = renderer.startup_timings();
                (s.gpu_init_ms, s.pipelines_ms, s.prewarm_ms)
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => (0.0, 0.0, 0.0),
        };
        let renderer_create_ms = renderer_started.elapsed().as_secs_f64() * 1000.0;
        // 显示层隧道表必须在首帧文本前注入;后端初始化时还没有 profile。
        if display.tunnel.is_some() {
            renderer.set_text_tunnel(display.tunnel.clone());
        }
        // UIF 等补丁的字符映射/整串规则同样必须在首帧文本前注入。
        if let Some(transform) = display.transform.clone() {
            renderer.set_text_transform(transform);
        }
        // 宿主附加字体字节(跨平台注入口):必须在任何字体枚举/文本解析前
        // 注入 —— 无系统字体的目标(浏览器)只有这一条来源;Android 用它
        // 补游戏指定 family。空 = 走平台默认枚举,行为与旧版一致。
        if !opts.font_bytes.is_empty() {
            renderer.add_font_bytes(&opts.font_bytes);
        }
        let text_warm_ms = if opts.warm_text {
            let started = Instant::now();
            renderer.warm_text();
            started.elapsed().as_secs_f64() * 1000.0
        } else {
            0.0
        };
        // 字体选择必须在任何文本绘制之前生效(此时还没人解析过 FONT,
        // 所以不需要清缓存;两个 setter 自己会清)。
        match &opts.font {
            FontChoice::Script => {}
            FontChoice::Family(family) => {
                if opts.font_lock {
                    renderer.set_force_font(Some(family.clone()));
                    log::info!(
                        target: "yu-font",
                        "[font] locked by host: all FONT requests -> family \"{family}\" \
                         (script NAME/NO/BNO and in-game selection ignored)"
                    );
                } else {
                    renderer.set_default_font(Some(family.clone()));
                    log::info!(
                        target: "yu-font",
                        "[font] host default family \"{family}\" \
                         (engine-default/empty names map to it; explicit in-game choice still wins)"
                    );
                }
            }
            FontChoice::HostFont(index) => {
                let bytes = opts.font_bytes.get(*index).ok_or_else(|| {
                    Failure::runtime(format!(
                        "FontChoice::HostFont({index}) 越界:font_bytes 只有 {} 项",
                        opts.font_bytes.len()
                    ))
                })?;
                let family = yu_font::families_from_bytes(bytes)
                    .into_iter()
                    .next()
                    .ok_or_else(|| {
                        Failure::runtime(format!(
                            "font_bytes[{index}] 没有可用 family(fontdb 未识别)"
                        ))
                    })?;
                if opts.font_lock {
                    renderer.set_force_font(Some(family.clone()));
                    log::info!(
                        target: "yu-font",
                        "[font] locked by host: font_bytes[{index}] -> family \"{family}\""
                    );
                } else {
                    renderer.set_default_font(Some(family.clone()));
                    log::info!(
                        target: "yu-font",
                        "[font] host default from font_bytes[{index}] -> family \"{family}\""
                    );
                }
            }
        }
        // 字体清单注入(手册无页;引擎语义 = EnumFontFamiliesExA 枚举,
        // 2026-10-24 政策按宿主能力实现并标注)。全量目录让游戏自带
        // 「設定→フォント」可切换;`FONTINFO[NAME]` 在脚本请求引擎默认名时
        // 改报宿主默认名(实际渲染字体)。
        let font_enum_ms;
        {
            let font_enum_started = Instant::now();
            let families = renderer.font_families();
            font_enum_ms = font_enum_started.elapsed().as_secs_f64() * 1000.0;
            let default_name = renderer.host_default_cp932();
            let mut engine_families = renderer.engine_default_names_cp932();
            for name in yu_font::ENGINE_DEFAULT_FAMILIES {
                let Ok(bytes) = yu_format::Codec::Cp932.encode(name, b"fontlist") else {
                    continue;
                };
                if !bytes.is_empty() && !engine_families.contains(&bytes) {
                    engine_families.push(bytes);
                }
            }
            // fontdb 的主 family 名是 ASCII 本地化别名;系统未装 MS Gothic
            // 时目录里没有它,但脚本仍可能写 ASCII 名,显示名也要认。
            for name in ["MS Gothic", "MS PGothic", "MS Mincho", "MS PMincho"] {
                let Ok(bytes) = yu_format::Codec::Cp932.encode(name, b"fontlist") else {
                    continue;
                };
                if !bytes.is_empty() && !engine_families.contains(&bytes) {
                    engine_families.push(bytes);
                }
            }
            log::info!(
                target: "yu-font",
                "[font] host font list for FONTINFO: {} entries ({})",
                families.len(),
                if opts.font_lock {
                    "font lock: in-game selection ignored"
                } else {
                    "in-game selector enabled"
                }
            );
            let mut state = state.borrow_mut();
            state.set_font_families(families);
            state.set_font_selection_meta(default_name, engine_families);
        }
        // 表面会话的文本合成器必须与渲染器同配置(补丁字体/隧道/变换/
        // 缺字回退/宿主字体),否则命令时刻写进表面的字形与显示路径不一致。
        if let Some(session) = &surface_session {
            let mut guard = session.borrow_mut();
            let text = guard.text_mut();
            if display.tunnel.is_some() {
                text.set_tunnel(display.tunnel.clone());
            }
            if let Some(transform) = display.transform.clone() {
                text.set_transform(Some(transform));
            }
            if !opts.font_bytes.is_empty() {
                text.add_font_bytes(&opts.font_bytes);
            }
            text.set_font_fallback(opts.tuning.font_fallback);
            if opts.warm_text {
                let _ = text.warm();
            }
            match &opts.font {
                FontChoice::Script => {}
                FontChoice::Family(family) => {
                    if opts.font_lock {
                        text.set_force_font(Some(family.clone()));
                    } else {
                        text.set_default_font(Some(family.clone()));
                    }
                }
                FontChoice::HostFont(index) => {
                    if let Some(bytes) = opts.font_bytes.get(*index) {
                        if let Some(family) = yu_font::families_from_bytes(bytes).into_iter().next()
                        {
                            if opts.font_lock {
                                text.set_force_font(Some(family));
                            } else {
                                text.set_default_font(Some(family));
                            }
                        }
                    }
                }
            }
        }
        if let Some(session) = &surface_session {
            #[cfg(feature = "backend-wgpu")]
            if let Renderer::Wgpu { renderer } = &mut renderer {
                renderer.set_surface_store(session.borrow().store_handle());
            }
        }
        log::info!(
            target: "yu-cli::engine",
            "startup: boot={boot_ms:.1}ms renderer={:.1}ms (create={renderer_create_ms:.1} gpu={gpu_init_ms:.1} pipelines={pipelines_ms:.1} prewarm={pipeline_prewarm_ms:.1}) font_enum={font_enum_ms:.1}ms text_warm={text_warm_ms:.1}ms total={:.1}ms",
            renderer_started.elapsed().as_secs_f64() * 1000.0,
            boot_started.elapsed().as_secs_f64() * 1000.0
        );
        let engine_new_ms = engine_new_started.elapsed().as_secs_f64() * 1000.0;
        let startup_timings = StartupTimings {
            boot_tables_ms: vm_boot_ms,
            boot_rest_ms,
            renderer_create_ms,
            gpu_init_ms,
            pipelines_ms,
            pipeline_prewarm_ms,
            font_enum_ms,
            warm_text_ms: text_warm_ms,
            engine_new_ms,
        };

        // E-mote:失败只记日志,SYSTEMINFO[EMOTE] 保持 0,不影响非 E-mote 工程。
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        let emote = build_emote_host(&renderer, &opts, viewport, emote_probe_order)
            .filter(|host| install_emote_host(&mut vm, &state, &project, host));

        let initial_clock_now = opts
            .clock
            .as_ref()
            .map_or_else(Instant::now, |clock| clock.0.now());
        Ok(Self {
            project,
            opts,
            identity,
            uif,
            vm: Some(vm),
            state: Some(state),
            #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
            emote,
            text_applied: 0,
            text_page_seq: 0,
            text_layer_seq: Vec::new(),
            sound,
            save_host,
            sound_diags: Vec::new(),
            sound_diags_dropped: 0,
            drained_diags: 0,
            frame_diag_totals: BTreeMap::new(),
            audio: None,
            movie_audio_buf: Vec::new(),
            movie_audio_file: None,
            movie_audio_samples: 0,
            movie_audio_track: false,
            movie_audio_born: false,
            movie_audio_rate_pending: false,
            movie_audio_silent_ticks: 0,
            movie_audio_stats_base: yu_sound::movie::MovieAudioStats::default(),
            movie_audio_silent_warned: false,
            movie_clock: None,
            clock: RealtimeClock::new(initial_clock_now),
            last_clock_drop_ms: 0,
            renderer,
            last_render_out: None,
            #[cfg(feature = "backend-wgpu")]
            last_wgpu_externals: None,
            direct_present: false,
            viewport,
            frame: 0,
            timeline: InputTimeline::new(),
            held: BTreeSet::new(),
            pressed_for: std::collections::BTreeMap::new(),
            deferred_release: BTreeSet::new(),
            pulses: BTreeSet::new(),
            cursor: (0, 0),
            last_frame: None,
            last_surface: None,
            last_surface_fresh: false,
            screen_identity: None,
            last_report: FrameReport::empty(0),
            last_render: None,
            last_capture_ms: 0.0,
            last_frame_build_ms: 0.0,
            last_preload_ms: 0.0,
            last_preload_assets: 0,
            last_preload_errors: 0,
            tick_history: VecDeque::with_capacity(120),
            render_history: VecDeque::with_capacity(120),
            boot_ms,
            events_drained: 0,
            main_finished: false,
            restart_requested: false,
            exited: false,
            suspended: false,
            capture_bridge,
            surface_session,
            startup_timings,
            last_tick_phases: TickPhases::default(),
        })
    }

    /// 注入平台音频出口(桌面宿主在 `Engine::new` 后调用;headless 不调)。
    /// 立即挂接当前声音状态;之后的 `restart` 自动重挂。
    pub fn attach_audio(&mut self, mut audio: Box<dyn AudioOut>) {
        if let Some(sound) = &self.sound {
            audio.attach(Arc::clone(sound));
        }
        self.audio = Some(audio);
    }

    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    /// 预枚举系统字体。已加载即 no-op(`run` 里按需补预热用)。
    pub fn warm_text(&mut self) {
        self.renderer.warm_text();
        if let Some(session) = &self.surface_session {
            let _ = session.borrow_mut().text_mut().warm();
        }
    }

    /// 系统字体源摘要(face 数 + 引擎默认 family 落到的文件)。
    ///
    /// 未预热且还没画过文本时为 `None`(此时调用 [`Engine::warm_text`] 或
    /// 直接看首帧 `text_diags` 的 `text.font_init`)。
    #[must_use]
    pub fn font_summary(&self) -> Option<&str> {
        self.renderer.font_summary()
    }

    /// 启动分段耗时(设备/管线/预热/字体枚举/引擎构造)。
    #[must_use]
    pub fn startup_timings(&self) -> StartupTimings {
        self.startup_timings
    }

    /// 上一 tick 分段耗时(探针开启时有效)。
    #[must_use]
    pub fn last_tick_phases(&self) -> TickPhases {
        self.last_tick_phases
    }

    /// 表面会话性能探针快照(`perf_probe` 开启时计数;否则为 0 快照)。
    #[must_use]
    pub fn surface_perf(&self) -> Option<yu_render_core::SurfacePerfSnapshot> {
        self.surface_session
            .as_ref()
            .map(|session| session.borrow().perf_snapshot())
    }

    /// 清空表面会话性能探针累计(稳态窗口测量前调用)。
    pub fn reset_perf_counters(&mut self) {
        if let Some(session) = &self.surface_session {
            session.borrow_mut().reset_perf();
        }
    }

    /// 当前强制字体 family(补丁字体 / `--font-lock`;`None` = 脚本语义)。
    ///
    /// 与 [`Engine::set_force_font`] 同一状态的只读视图,供宿主/诊断确认
    /// “补丁字体到底有没有生效”。
    #[must_use]
    pub fn forced_font(&self) -> Option<&str> {
        self.renderer.force_font()
    }

    /// 运行期切换强制字体(`None` = 恢复脚本语义)。下一次文本绘制生效。
    pub fn set_force_font(&mut self, family: Option<String>) {
        if let Some(session) = &self.surface_session {
            session
                .borrow_mut()
                .text_mut()
                .set_force_font(family.clone());
        }
        self.renderer.set_force_font(family);
    }

    /// 运行期切换宿主默认字体(`None` = 恢复脚本语义)。下一次文本绘制生效。
    ///
    /// 只影响脚本未指定或指定引擎默认 family 的文本;游戏内明确选择的
    /// 其它字体仍优先。
    pub fn set_default_font(&mut self, family: Option<String>) {
        if let Some(session) = &self.surface_session {
            session
                .borrow_mut()
                .text_mut()
                .set_default_font(family.clone());
        }
        self.renderer.set_default_font(family);
    }

    pub fn entry(&self) -> &str {
        &self.opts.entry
    }

    /// 游戏身份(游戏名 / YU-RIS 版本 / 内核版本 / 可选窗口图标)。
    ///
    /// 宿主层变量:桌面宿主拿它设窗口标题与图标,serve 拿它填
    /// `/api/status.identity`;内核语义不读它。
    pub fn identity(&self) -> &crate::identity::Identity {
        &self.identity
    }

    /// UIF 数据层配置(无 = None);供宿主 UI 文案变换。
    #[must_use]
    pub fn uif_profile(&self) -> Option<&crate::uif::UifProfile> {
        self.uif.as_ref()
    }

    /// 窗口标题:UIF 的 `window_manager.overwrite_title` 优先;否则把
    /// `text_processor` 的 UI 规则应用到展示名,再拼内核后缀。
    #[must_use]
    pub fn window_title(&self) -> String {
        let Some(uif) = self.uif.as_ref() else {
            return self.identity.window_title();
        };
        if let Some(title) = uif.window_title.as_deref() {
            return title.to_string();
        }
        let display = uif.apply_ui(self.identity.display_title());
        self.identity.window_title_for(&display)
    }

    /// 取走脚本 `WINDOW[NO=0 CAPTION=]` 的待上屏标题(原始字节)。
    ///
    /// 官方 `WINDOW` 的 CAPTION 同时更新窗口状态和原生标题栏;gfx 状态
    /// 已由 [`yu_gfx::GfxState`] 保存,这里给宿主一个一次性取件口。
    pub fn take_window_caption(&mut self) -> Option<Vec<u8>> {
        let state = self.state.clone()?;
        let caption = state.borrow_mut().take_window_caption();
        caption
    }

    /// 同 [`Self::take_window_caption`],按窗口标题的 CP932 语义解码成
    /// 宿主可直接 `set_title` 的字符串。UTF-8 优先(本地化构建),否则
    /// 按 CP932 lossy 解码。
    pub fn take_window_caption_text(&mut self) -> Option<String> {
        let bytes = self.take_window_caption()?;
        if bytes.is_empty() {
            return None;
        }
        let text = match String::from_utf8(bytes.clone()) {
            Ok(text) => text,
            Err(_) => {
                let (chars, _) = yu_format::Codec::Cp932.decode_lossy(&bytes);
                chars.into_iter().collect()
            }
        };
        let text = text.trim_end_matches('\0').trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    fn clock_now(&self) -> Instant {
        self.opts
            .clock
            .as_ref()
            .map_or_else(Instant::now, |clock| clock.0.now())
    }

    pub fn backend(&self) -> &'static str {
        self.renderer.backend_name()
    }

    /// E-mote 完整呈现链路是否可用(与 `SYSTEMINFO[EMOTE]` 同源)。
    pub fn emote_capability(&self) -> bool {
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        {
            self.emote
                .as_ref()
                .is_some_and(|host| host.borrow().capability())
        }
        #[cfg(not(all(feature = "emote", not(target_arch = "wasm32"))))]
        {
            false
        }
    }

    /// 本帧 E-mote 外部画面:推进玩家、按图层注册渲染目标。
    #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
    fn update_emote(&mut self, frame: &CompositorFrame, now_ms: u32) -> EmoteExternals {
        let Some(host) = &self.emote else {
            return EmoteExternals::default();
        };
        let maps = Self::emote_external_maps(&mut host.borrow_mut(), frame, now_ms);
        if let Some(session) = &self.surface_session {
            let frame_no = self.frame;
            let mut session = session.borrow_mut();
            for (layer, width, height, rgba) in &maps.cpu_layers {
                session.register_external_layer(
                    layer,
                    *width,
                    *height,
                    rgba.clone(),
                    frame_no,
                );
            }
        }
        #[cfg(feature = "backend-wgpu")]
        let gpu_empty = maps.gpu.is_empty();
        #[cfg(not(feature = "backend-wgpu"))]
        let gpu_empty = true;
        if !gpu_empty {
            if let Some(state) = &self.state {
                state.borrow_mut().note_external_frame();
            }
        }
        maps
    }

    /// 推进 E-mote 玩家并把本帧画面注册成渲染器外部纹理。
///
/// 输入帧的 E-mote 层仍保持 `TextureRef::Asset(.psb)`;这里只产出
/// 图层/资产两张查表,不改帧契约。
#[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
pub(crate) fn emote_external_maps(
    host: &mut yu_emote_host::EmoteHost,
    frame: &CompositorFrame,
    now_ms: u32,
) -> EmoteExternals {
    let mut maps = EmoteExternals::default();
    // E-mote players are tied to the script layer object (official keeps
    // the player alive while the layer is hidden/off-screen). Do not release
    // them merely because a frame omits the layer: later `EMOTE` commands
    // still target the same player. Asset changes/rebuilds are handled by
    // `EmoteHost::probe_layer`.
    let mut views = BTreeMap::new();
    for layer in frame
        .layers
        .iter()
        .filter(|layer| layer.emote && matches!(layer.texture, TextureRef::Asset(_)))
    {
        // Official `FUN_00413dc8` consumes the layer's affine fields:
        // `FX/FY` (pixel ×100), `FBX` (percent ×100), `FRZ` (degrees ×100)
        // and `FMD` (0xRRGGBB; neutral 0x808080 skips SetColor).
        let affine = &layer.transform.affine;
        let md = affine.md;
        let color = (md != 0x0080_8080).then_some(((md as u32) << 8) | 0xff);
        let view = yu_emote_host::EmoteLayerView {
            fx: layer.transform.x as f32,
            fy: layer.transform.y as f32,
            scale: (affine.bx / 10000.0) as f32,
            rotation: -((affine.rz as f32) * std::f32::consts::PI / 18000.0),
            color,
        };
        views.insert(layer.id.as_bytes().to_vec(), view);
    }
    if let Err(diag) = host.prepare(now_ms, &views) {
        log::warn!(target: "yu-emote", "[emote] prepare 失败: {diag}");
    }
    for texture in host.frame_textures() {
        match &texture.image {
            yu_emote_host::EmoteFrameImage::Gpu {
                id,
                view,
                width,
                height,
            } => {
                #[cfg(feature = "backend-wgpu")]
                {
                    let external = yu_backend_wgpu::ExternalTexture {
                        id: *id,
                        view: view.clone(),
                        width: *width,
                        height: *height,
                    };
                    maps.gpu.insert_asset(&texture.asset, external.clone());
                    maps.gpu.insert_layer(&texture.layer, external);
                }
                #[cfg(not(feature = "backend-wgpu"))]
                let _ = (id, view, width, height);
            }
            yu_emote_host::EmoteFrameImage::Cpu { image } => {
                maps.cpu_layers.push((
                    yu_gfx::LayerId::new(texture.layer.clone()),
                    image.width,
                    image.height,
                    image.rgba.clone(),
                ));
            }
        }
    }
    maps
}

    /// 当前实际生效的影片后端标签(`builtin` / `external` / `none`)。
    ///
    /// `movie_backend=auto` 的最终选择要到第一次 `MOVIE[FILE]` 的 `open`
    /// 才确定;在那之前返回 `"none"`。状态浮层用它回答“到底有没有走硬解”。
    pub fn movie_backend_active(&mut self) -> &'static str {
        match self.vm.as_mut().and_then(|vm| vm.movie_host_mut()) {
            Some(host) => host.backend_label(),
            None => "none",
        }
    }

    /// wgpu 渲染器(仅 `--backend wgpu`)。桌面宿主用它复用同一个
    /// instance/device/queue 创建窗口 surface,避免第二个 GPU 设备。
    #[cfg(feature = "backend-wgpu")]
    pub fn wgpu_renderer(&self) -> Option<&WgpuRenderer> {
        match &self.renderer {
            Renderer::Wgpu { renderer } => Some(renderer),
        }
    }

    #[cfg(feature = "backend-wgpu")]
    pub fn wgpu_renderer_mut(&mut self) -> Option<&mut WgpuRenderer> {
        match &mut self.renderer {
            Renderer::Wgpu { renderer } => Some(renderer),
        }
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    pub fn frame(&self) -> u64 {
        self.frame
    }

    pub fn boot_ms(&self) -> f64 {
        self.boot_ms
    }

    pub fn events_drained(&self) -> u64 {
        self.events_drained
    }

    pub fn events_dropped(&self) -> u64 {
        self.vm.as_ref().map(|vm| vm.events_dropped()).unwrap_or(0)
    }

    pub fn last_report(&self) -> &FrameReport {
        &self.last_report
    }

    pub fn last_surface(&self) -> Option<&Surface> {
        self.last_surface.as_deref()
    }

    /// 最近一帧呈现面的**共享句柄**(取证路径用;不复制像素)。
    ///
    /// 与 [`Self::last_surface`] 的区别只是返回 `Arc`:宿主把它们塞进环形
    /// 缓冲/落盘队列时需要持有,裸借用活不过那一帧。
    #[must_use]
    pub fn last_surface_shared(&self) -> Option<Arc<Surface>> {
        self.last_surface.as_ref().map(Arc::clone)
    }

    /// `last_surface` 是否为本帧新读回的 CPU 像素(流式呈现下为 false;
    /// 显式 `refresh_screen_surface` 后恢复 true)。
    #[must_use]
    pub fn last_surface_is_fresh(&self) -> bool {
        self.last_surface_fresh
    }

    /// 最近一帧的 `display` JSON(按需生成,不逐帧持有)。
    pub fn display_json(&self) -> Option<String> {
        self.last_frame.as_deref().map(json::to_display_json)
    }

    pub fn last_frame(&self) -> Option<&CompositorFrame> {
        self.last_frame.as_deref()
    }

    /// 最近一帧的完整后端报告(跳过项/缺失资产/文本计数,诊断用)。
    pub fn render_report(&self) -> Option<&RenderReport> {
        self.last_render.as_deref()
    }

    /// 上一帧 `SAVE` 抓帧耗时(毫秒;`tick`/`render` 之外的墙钟)。
    pub fn capture_ms(&self) -> f64 {
        self.last_capture_ms
    }

    /// GPU 资源计数 `(合成目标, 组离屏, 快照)`;soft 后端为 `None`。
    pub fn gpu_resource_counts(&self) -> Option<(usize, usize, usize)> {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => Some(renderer.resource_counts()),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    /// 全部 GPU 目标占用字节(诊断;soft 后端为 `None`)。
    pub fn target_bytes(&self) -> Option<usize> {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => Some(renderer.target_bytes()),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    /// 上一帧合成帧装配耗时(`GfxState::frame()`;包含在 `tick_ms` 内)。
    pub fn frame_build_ms(&self) -> f64 {
        self.last_frame_build_ms
    }

    /// 上一 tick 命令时刻资产预热耗时(毫秒;含在 `tick_ms` 内)。
    pub fn preload_ms(&self) -> f64 {
        self.last_preload_ms
    }

    /// 上一 tick 预热的资产数/失败数(失败由 `TextureStore` 缓存,
    /// 渲染阶段照常产出 `asset.*` 诊断)。
    pub fn preload_counts(&self) -> (u64, u64) {
        (self.last_preload_assets, self.last_preload_errors)
    }

    /// 本帧 ops/passes 构成(长帧取证;按需调用,不进逐帧热路径)。
    ///
    /// `top` = 目标层排行榜长度。回答「这一帧的几万条 op 到底压在哪几个层
    /// 上」,是区分「组内精灵组装」与「屏幕直绘」的第一手事实。
    pub fn frame_op_summary(&self, top: usize) -> Option<FrameOpSummary> {
        let frame = self.last_frame.as_deref()?;
        let mut summary = FrameOpSummary::default();
        let mut targets: BTreeMap<String, usize> = BTreeMap::new();
        let mut screen_layers: Vec<String> = Vec::new();

        // 立绘层属性:fill 是「基图退化成纯色」时的实际颜色,必须看得到。
        let mut sprite_layers: Vec<String> = Vec::new();
        for layer in &frame.layers {
            let name = layer.id.display();
            if !name.contains("SPL") {
                continue;
            }
            let tex = match &layer.texture {
                yu_gfx::TextureRef::Asset(key) => format!("asset:{}", String::from_utf8_lossy(key)),
                yu_gfx::TextureRef::Snapshot(id) => format!("snap:{}", id.0),
                yu_gfx::TextureRef::SolidBlack1x1 => "solid1x1".to_string(),
                yu_gfx::TextureRef::Offscreen(id) => format!("off:{}", id.display()),
                yu_gfx::TextureRef::Movie { frame, .. } => format!("movie:{frame}"),
                yu_gfx::TextureRef::None => "none".to_string(),
            };
            sprite_layers.push(format!(
                "{name} a={} vis={} xy=({:.1},{:.1}) tex={} fill={:?} size={:?}",
                layer.alpha,
                layer.visible,
                layer.transform.x,
                layer.transform.y,
                tex,
                layer.fill.map(|p| (p[0], p[1], p[2], p[3])),
                layer.image_size().map(|s| (s.width, s.height)),
            ));
        }
        for pass in &frame.passes {
            let on_screen = matches!(&pass.target, PassTarget::Screen);
            match &pass.target {
                PassTarget::Screen => summary.screen_passes += 1,
                PassTarget::Offscreen(_) => summary.offscreen_passes += 1,
                PassTarget::Texture(_) => summary.texture_passes += 1,
            }
            for op in &pass.ops {
                let target = match op {
                    Op::Layer(layer) => {
                        summary.layer_ops += 1;
                        if on_screen {
                            let tex = match &layer.texture {
                                yu_gfx::TextureRef::Asset(key) => {
                                    format!("asset:{}", String::from_utf8_lossy(key))
                                }
                                yu_gfx::TextureRef::Snapshot(id) => format!("snap:{}", id.0),
                                yu_gfx::TextureRef::SolidBlack1x1 => "solid1x1".to_string(),
                                yu_gfx::TextureRef::Offscreen(id) => {
                                    format!("off:{}", id.display())
                                }
                                yu_gfx::TextureRef::Movie { frame, .. } => {
                                    format!("movie:{frame}")
                                }
                                yu_gfx::TextureRef::None => "none".to_string(),
                            };
                            screen_layers.push(format!(
                                "{}@{}[{}]{} xy=({:.1},{:.1}) size={:?}",
                                layer.id.display(),
                                layer.alpha,
                                tex,
                                if layer.fill.is_some() { "+fill" } else { "" },
                                layer.transform.x,
                                layer.transform.y,
                                layer.image_size().map(|s| (s.width, s.height))
                            ));
                        }
                        layer.id.display()
                    }
                    Op::Group(group) => {
                        summary.group_ops += 1;
                        group.layer.id.display()
                    }
                    Op::Transition(transition) => {
                        summary.transition_ops += 1;
                        summary.transition_chain.push(format!(
                            "{} from={:?} to={:?} fade={:.1} t={} ta={} tid={} from_layer={:?} to_layer={:?}",
                            transition.layer.id.display(),
                            transition.from,
                            transition.to,
                            transition.fade,
                            transition.t,
                            transition.ta,
                            transition
                                .tid
                                .as_ref()
                                .map(|t| t.display())
                                .unwrap_or_else(|| "<none>".into()),
                            transition.from_layer.as_ref().map(|l| l.display()),
                            transition.to_layer.as_ref().map(|l| l.display()),
                        ));
                        transition.layer.id.display()
                    }
                };
                *targets.entry(target).or_insert(0) += 1;
            }
        }
        let mut rows: Vec<(String, usize)> = targets.into_iter().collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(top);
        summary.top_targets = rows;
        // 命令时刻直接表面路径已删除 表面命令 DTO;生产实例不再保留命令
        // 序列(原 旧表面命令队列 在旧生产路径也恒为空)。命令计数/耗时
        // 统一从 `surface_perf()` 读取,以下命令链诊断字段保持空。
        summary.screen_layers = screen_layers;
        summary.sprite_layers = sprite_layers;
        Some(summary)
    }

    /// 最近一帧的渲染阶段耗时(微秒;wgpu 后端;soft 为 `None`)。
    pub fn render_phases(&self) -> Option<RenderPhases> {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => Some(renderer.render_phases()),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }



    pub fn textures_cached(&self) -> usize {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.textures().cache_len(),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => 0,
        }
    }

    /// 纹理解码数(与 `cache_len` 同源,便于对账)。
    pub fn textures_decoded(&self) -> usize {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => renderer.textures().decoded_count() as usize,
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => 0,
        }
    }

    /// 资产缓存常驻字节 + 已回收条目数(诊断)。
    ///
    /// 用来区分「越打越卡」的两种成因:常驻字节贴近预算 = 预算在工作,
    /// 卡顿更可能来自重复解码;常驻字节停在低位而帧时间仍上涨 ⇒ 问题不在
    /// 纹存(往 GPU 目标/快照/op 日志方向查)。
    pub fn texture_cache_bytes(&self) -> (usize, u64) {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer } => {
                let store = renderer.textures();
                (store.resident_bytes(), store.evicted_count())
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => (0, 0),
        }
    }

    pub fn tick_avg_ms(&self) -> f64 {
        average(&self.tick_history)
    }

    pub fn render_avg_ms(&self) -> f64 {
        average(&self.render_history)
    }

    /// 推进一个逻辑帧并渲染。`Instant` 只用于报告,不进语义。
    ///
    /// 该路径是 headless/用例/基准用的“尽快跑完”模式：**不向设备推音频**。
    /// 实时出声走 [`Engine::tick_realtime`]（`serve`）。
    pub fn tick(&mut self) -> CliResult<RenderedFrame> {
        let now_ms = (self.frame as u32).saturating_mul(self.opts.frame_ms());
        self.last_clock_drop_ms = 0;
        // 确定性路径:脚本只看到固定 tick 时钟(用例/golden 可复现)。
        if let Some(vm) = self.vm.as_mut() {
            vm.set_live_clock(None);
        }
        let outcome = self.tick_inner(now_ms, 0, RenderSink::Offscreen)?;
        Ok(RenderedFrame {
            surface: outcome
                .surface
                .ok_or_else(|| Failure::runtime("离屏 tick 缺少呈现面"))?,
            report: outcome.report,
        })
    }

    /// 固定步长 + 桌面直出:把本帧 screen pass 直接编码进宿主提供的目标。
    #[cfg(feature = "backend-wgpu")]
    pub fn tick_to_target(
        &mut self,
        target: &DirectRenderTarget<'_>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> CliResult<FrameReport> {
        let now_ms = (self.frame as u32).saturating_mul(self.opts.frame_ms());
        self.last_clock_drop_ms = 0;
        if let Some(vm) = self.vm.as_mut() {
            vm.set_live_clock(None);
        }
        let outcome = self.tick_inner(now_ms, 0, RenderSink::Direct { target, encoder })?;
        Ok(outcome.report)
    }

    /// 实时推进（`serve`/桌面用）：逻辑时钟按**真实墙钟**走，声音状态与
    /// 设备输出使用同一毫秒增量，避免 1000/fps 取整造成的系统性欠载。
    ///
    /// 墙钟按微秒累计后再取整，60Hz 下得到 16/17ms 交替的增量，
    /// 长期平均与设备消费一致。**默认不设单步上限**：脚本淡出/补间按
    /// `@_OS_TIME(1)` 的墙钟差推进，截断会让动画永久落后于真实时间
    /// （2026-10-24 实测 2 帧上限丢 6.58s）。上限只作显式调试开关，
    /// 启用后丢弃量记入帧报告 `lag_ms` 并打诊断，不静默。
    pub fn tick_realtime(&mut self) -> CliResult<RenderedFrame> {
        self.tick_realtime_at(self.clock_now())
    }

    /// [`Engine::tick_realtime`] 的注入缝：宿主/测试给出单调时刻。
    pub fn tick_realtime_at(&mut self, now: Instant) -> CliResult<RenderedFrame> {
        let (now_ms, delta_ms) = self.advance_realtime(now);
        let outcome = self.tick_inner(now_ms, delta_ms, RenderSink::Offscreen)?;
        Ok(RenderedFrame {
            surface: outcome
                .surface
                .ok_or_else(|| Failure::runtime("离屏 tick 缺少呈现面"))?,
            report: outcome.report,
        })
    }

    /// 实时桌面直出:把本帧 screen pass 直接编码进宿主提供的 swapchain frame。
    #[cfg(feature = "backend-wgpu")]
    pub fn tick_realtime_to_target(
        &mut self,
        target: &DirectRenderTarget<'_>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> CliResult<FrameReport> {
        let now = self.clock_now();
        let (now_ms, delta_ms) = self.advance_realtime(now);
        let outcome = self.tick_inner(now_ms, delta_ms, RenderSink::Direct { target, encoder })?;
        Ok(outcome.report)
    }

    fn advance_realtime(&mut self, now: Instant) -> (u32, u32) {
        let (now_ms, delta_ms, dropped_ms) = self.clock.advance(now);
        self.last_clock_drop_ms = dropped_ms;
        if dropped_ms > 0
            && (self.clock.dropped_frames <= 3 || self.clock.dropped_frames % 600 == 0)
        {
            log::warn!(
                target: "yu-cli::engine",
                "[clock] 显式 max_step 上限丢弃 {dropped_ms}ms(本帧);累计 {}ms / {} 帧 —— \
                 该路径会让动画慢于真实时间,仅限调试",
                self.clock.dropped_total_ms,
                self.clock.dropped_frames
            );
        }
        // 命令时刻墙钟:以本 tick 的逻辑毫秒为底,查询时按真实流逝补足。
        // 官方 `@_OS_TIME` 每次读 `GetTickCount`;淡出/补间用 `now - t0`,
        // 不能把本 tick 内先跑完的装载/解构耗时算进下一次查询。
        if let Some(vm) = self.vm.as_mut() {
            vm.set_live_clock(Some(HostClock::new(now, now_ms)));
        }
        (now_ms, delta_ms)
    }

    /// 暂停/无客户端时调用：丢弃暂停期间的真实时间，恢复时不快进。
    pub fn reset_realtime_clock(&mut self) {
        self.clock.reset(self.clock_now());
    }

    /// 设置实时 tick 的单步上限（毫秒）。**默认关闭**；仅供调试复现
    /// “长帧截断”症状。启用后超出的墙钟时间会被丢弃并计入帧报告 `lag_ms`。
    pub fn set_max_step_ms(&mut self, ms: u32) {
        self.clock.cap_ms = Some(ms.max(1));
    }

    /// 关闭单步上限（回到与官方同构的墙钟语义；默认状态）。
    pub fn clear_max_step_ms(&mut self) {
        self.clock.cap_ms = None;
    }

    /// 当前单步上限毫秒；`0` = 不截断。
    pub fn max_step_ms(&self) -> u32 {
        self.clock.cap_ms.unwrap_or(0)
    }

    /// 因显式上限累计丢弃的墙钟毫秒（`0` = 从未丢）。
    pub fn clock_dropped_ms(&self) -> u64 {
        self.clock.dropped_total_ms
    }

    /// 每个任务每次泵的命令上限(宿主 `--pump-cap`;`None` = 官方同构的
    /// 无限泵)。开启后长脚本会跨多帧续跑,是**显式的宿主调度分歧**
    /// (DIV-HOST-002),默认关闭。
    pub fn set_pump_cap(&mut self, cap: Option<usize>) {
        if let Some(vm) = self.vm.as_mut() {
            vm.set_pump_cap(cap);
        }
    }

    fn tick_inner(
        &mut self,
        now_ms: u32,
        _audio_delta_ms: u32,
        sink: RenderSink<'_>,
    ) -> CliResult<TickOutcome> {
        // 上一帧的 `CompositorFrame` 仍持有所有 `Arc<Layer>`;若不清掉,本 tick
        // 每条 CG 参数修改都会触发 `Arc::make_mut` 整层克隆。官方层对象原地
        // 改写;这里在 VM 执行前释放上一帧投影,层 Arc 恢复唯一。
        self.last_frame = None;
        let vm = self
            .vm
            .as_mut()
            .ok_or_else(|| Failure::runtime("engine 未启动"))?;
        let tick_started = Instant::now();
        // 资产预取(默认关):从存活任务的脚本声明链预测**本 tick 后续**
        // 的 `CG[FILE]`,在 VM 执行前提交后台解码。入场脚本常在一个 tick
        // 内跑完几十条 `CG`(frame 78 实测 VM 109ms、preload 13ms),解码
        // 与 VM 执行重叠;没赶上时 tick 末尾的同步预载照旧,像素不变。
        // 声明链前瞻每 60 帧跑一次:场景脚本变化很慢,每 tick 全脚本扫描
        // 会白烧 CPU(实测 +1.5ms/tick)。真正生效的是本 tick 末对
        // `CG[FILE]` 实声明 key 的异步解码提交。
        if self.renderer.prefetch_enabled() && self.frame % 60 == 0 {
            let keys = vm.prefetch_declarations(self.opts.tuning.prefetch_window);
            if !keys.is_empty() {
                let queued = self.renderer.prefetch_assets(&keys);
                if let Some(session) = &self.surface_session {
                    let _ = session.borrow_mut().prefetch_assets(&keys);
                }
                if queued > 0 && self.opts.tuning.asset_timing {
                    log::warn!(
                        target: "yu-engine",
                        "[prefetch] frame={} candidates={} queued={}",
                        self.frame.wrapping_add(1),
                        keys.len(),
                        queued
                    );
                }
            }
        }
        // 布局前注入 `TEXT[ID]` 目标层的表面尺寸(官方 `FUN_00404914`
        // 读 `*(L+0x34)+0x78/+0x7c`);层不存在 ⇒ None,官方入口直接返回。
        {
            let layer = vm.text_layer_id().to_vec();
            let size = self.state.as_ref().and_then(|state| {
                if layer.is_empty() {
                    None
                } else {
                    state.borrow().text_layer_surface(&layer)
                }
            });
            vm.set_text_window(size);
        }
        let chain = vm.tick_at(now_ms, &self.timeline);
        // **tick 内部分段**(`tuning.tick_split`):真机出现过
        // `tick=441ms` 而 `build=20ms`/`render=35ms`/`cmds` 与邻帧相同的情况
        // —— 有 ~380ms 不在既有三个子项里,必须拆开定位。
        let t_vm = tick_started.elapsed();
        let commands_pumped = chain.commands_pumped;
        self.main_finished |= chain.main_finished;
        if let Some(exit) = chain.program_exit {
            // `END`:程序级退出。`main_finished` 供宿主关窗;`restart` 只暴露,
            // 内核不重启进程(官方在进程收尾用 CreateProcessA 重启自身)。
            self.main_finished = true;
            self.restart_requested = exit.restart;
            self.exited = true;
        }
        let mut sound_stats = yu_sound::DecodeStats::default();
        if let Some(sound) = &self.sound {
            // 音频线程是时钟:这里只取诊断/解码统计,不生产 PCM。
            // 锁中毒降级:回调线程 panic 过的锁仍可取回内部
            // 数据(前一时刻的合法状态),降级继续,不 panic。
            let mut guard = sound
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sound_stats = guard.take_decode_stats();
            let mut fresh = guard.take_diags();
            self.sound_diags.append(&mut fresh);
            if self.sound_diags.len() > SOUND_DIAG_CAP {
                let drop = self.sound_diags.len() / 2;
                self.sound_diags.drain(..drop);
                self.sound_diags_dropped += drop as u64;
            }
        }
        self.frame = self.frame.saturating_add(1);
        // 事件 drain:统计 + trace/golden 记录。存档/文件域事实
        // (`FILEACT`/`FILEINFO`/`SAVEINFO`)已在 `Vm::emit` 的命令时刻
        // 同步喂给 `SaveHost`(与 Graphics/Sound 同口径),这里不得重复消费。
        let events = vm.take_events();
        self.events_drained += events.len() as u64;
        // 自动文本增量必须在这里取:后面会调用 `&mut self` 方法,`vm`
        // 的借用必须在此之前结束。官方 `FUN_004046fc` 的布局已在
        // `vm.tick_at` 内完成,这里只做增量投影。
        let text_frame = if vm.text_output_mode() == 1 {
            let same = vm.text_layer_id() == self.text_layer_seq.as_slice()
                && vm.text_page_clear_seq() == self.text_page_seq;
            let since = if same { self.text_applied } else { 0 };
            let frame = vm.text_frame(since);
            self.text_applied = frame.total_steps;
            self.text_page_seq = frame.page_clear_seq;
            self.text_layer_seq = frame.layer_id.clone();
            Some(frame)
        } else {
            None
        };
        // `MOUSE[X/Y]`:内核已改脚本可见坐标;宿主同步到时间线,下一帧
        // 的光标与脚本看到的一致(引擎同时 SetCursorPos)。
        let warp = vm.input_state_mut().take_cursor_warp();
        let (cursor_x, cursor_y) = vm.input().cursor();
        if let Some((x, y)) = warp {
            self.cursor = (x.unwrap_or(cursor_x), y.unwrap_or(cursor_y));
            self.sync_input();
        }
        // 脉冲已在本次 tick 消费(InputTimeline 只在该精确帧读 pulses)。
        self.pulses.clear();
        // 极短点击:按下已被本次 tick 看到,现在补上延迟的抬起。
        if !self.deferred_release.is_empty() {
            let releases = std::mem::take(&mut self.deferred_release);
            for name in releases {
                self.held.remove(&name);
                self.pressed_for.remove(&name);
            }
            self.sync_input();
        }
        // 官方 `CG[FILE]` 在命令处理体内同步装载纹理。gfx 不做文件 I/O;
        // 这里在 tick 末尾把本 tick 新登记的资产解码 + 上传,渲染首用命中原图。
        // 与官方一样发生在命令所在帧,而不是首次参与合成的帧。
        let mut preloads = self
            .state
            .as_ref()
            .map(|state| state.borrow_mut().take_preloads())
            .unwrap_or_default();
        // `.psb` 由 E-mote 宿主直接读原始字节,不能进图片解码预热。
        if let Some(state) = &self.state {
            let state = state.borrow();
            preloads.retain(|key| !state.is_emote_asset(key));
        }
        // 命令时刻 `SurfaceSession` 已同步解码的资产直接共享 `Arc<Texture>`
        // 给渲染器资产缓存,避免同一张图在会话/渲染器两处各解码一次。
        let mut shared_preloads = 0u64;
        if !preloads.is_empty() {
            let session_store = self
                .surface_session
                .as_ref()
                .map(|session| session.borrow().store_handle());
            if let Some(store) = session_store {
                let mut remaining = Vec::with_capacity(preloads.len());
                for key in preloads {
                    let shared = store.borrow().asset(&key);
                    if let Some(texture) = shared {
                        self.renderer.textures_mut().insert_shared(&key, texture);
                        shared_preloads += 1;
                    } else {
                        remaining.push(key);
                    }
                }
                preloads = remaining;
            }
        }
        if preloads.is_empty() && shared_preloads == 0 {
            self.last_preload_ms = 0.0;
            self.last_preload_assets = 0;
            self.last_preload_errors = 0;
        } else if self.renderer.prefetch_enabled() {
            // 预取模式(`tuning.prefetch`):`CG[FILE]` 声明的资产只读取包
            // 字节并交给后台解码线程,**不**在本 tick 同步解码/上传。首用
            // 时 `resolve` 命中预取池(零解码)或按原路径同步兜底 ⇒ 像素
            // 不变,只是把解码从"声明帧"摊到真正使用的帧。
            let started = Instant::now();
            let queued = self.renderer.prefetch_assets(&preloads);
            self.last_preload_ms = started.elapsed().as_secs_f64() * 1000.0;
            self.last_preload_assets = shared_preloads + preloads.len() as u64;
            self.last_preload_errors = 0;
            if self.opts.tuning.asset_timing {
                log::warn!(
                    target: "yu-engine",
                    "[preload] frame={} async declared={} queued={} submit_ms={:.1}",
                    self.frame.wrapping_add(1),
                    preloads.len(),
                    queued,
                    self.last_preload_ms
                );
            }
        } else {
            let started = Instant::now();
            let (assets, errors) = self.renderer.preload_assets(&preloads);
            // 渲染器已解码的资产反向共享给 `SurfaceSession`,否则会话在
            // 本 tick 文本阶段处理 `CG` 表面命令时会再次解码同一张图。
            if let Some(session) = &self.surface_session {
                let store = session.borrow().store_handle();
                let mut store = store.borrow_mut();
                for key in &preloads {
                    if let Some(texture) = self.renderer.textures_mut().cached_shared(key) {
                        store.provide_asset_arc(key.clone(), texture);
                    }
                }
            }
            self.last_preload_ms = started.elapsed().as_secs_f64() * 1000.0;
            self.last_preload_assets = shared_preloads + assets;
            self.last_preload_errors = errors;
            if self.opts.tuning.asset_timing {
                log::warn!(
                    target: "yu-engine",
                    "[preload] frame={} assets={} errors={} ms={:.1}",
                    self.frame.wrapping_add(1),
                    assets,
                    errors,
                    self.last_preload_ms
                );
            }
        }
        let t_after_preload = tick_started.elapsed();
        self.sync_movie_overlay(u64::from(now_ms));
        self.sync_movie_audio();
        // 影片同步单独计时:`text` 段此前把 sync_movie_* 也算进去,
        // 真机 120fps 下分不清是影片同步还是文本渲染在吃预算。
        let t_after_movie = tick_started.elapsed();
        // 文本缓冲必须每逻辑帧在**本 tick 最后一条 Text/CLEAR 之后、
        // frame() 之前**同步。证据:手册 `text/text.html`;REA
        // `FUN_004046fc`(每帧推进)`0x4046fc`、`TEXT[CLEAR]` `0x453894`
        // → `FUN_004638e4`。
        {
            let state = self
                .state
                .as_ref()
                .ok_or_else(|| Failure::runtime("engine 未启动"))?;
            let mut gfx = state.borrow_mut();
            match text_frame {
                Some(frame) => {
                    // 自动模式:官方 `FUN_004046fc`/`FUN_00404914` 逐字把
                    // 文本写进 `TEXT[ID]` 层表面。VM 已维护“已提交 step
                    // 日志”,这里只做增量应用;后端不自建计时/reveal。
                    gfx.apply_text_frame(&frame);
                }
                None => {
                    // 手动模式(ERIS 正文走 `CGACT[TEXT]`):官方不调用
                    // `FUN_00404914`,没有自动绘制;已提交像素(若有)保留,
                    // **不**清自动层。只清待显示诊断镜像,避免
                    // `VmEvent::Text` 无界累积。
                    gfx.clear_text_pending();
                }
            }
            // 文本步进产生的 TextGlyph/Clear 已在 GfxState 内命令时刻直接执行。
        }
        let t_after_text = tick_started.elapsed();
        let probe_tick = self.opts.tuning.perf_probe || self.opts.tuning.tick_split;
        let build_started = Instant::now();
        let gfx_frame_started = probe_tick.then(Instant::now);
        let frame = Arc::new(
            self.state
                .as_ref()
                .ok_or_else(|| Failure::runtime("engine 未启动"))?
                .borrow()
                .frame(),
        );
        let gfx_frame_us = gfx_frame_started
            .map(|started| started.elapsed().as_micros() as u64)
            .unwrap_or(0);
        let mut root_compose_us = 0u64;
        let mut prune_us = 0u64;
        if let Some(session) = &self.surface_session {
            let root_started = probe_tick.then(Instant::now);
            session
                .borrow_mut()
                .update_root_shared(Arc::clone(&frame));
            if let Some(started) = root_started {
                root_compose_us = started.elapsed().as_micros() as u64;
            }
            if let Some(state) = &self.state {
                let live: std::collections::BTreeSet<u64> = state
                    .borrow()
                    .live_snapshot_ids()
                    .into_iter()
                    .map(|id| id.0)
                    .collect();
                let prune_started = probe_tick.then(Instant::now);
                session.borrow_mut().prune_snapshots(&live);
                if let Some(started) = prune_started {
                    prune_us = started.elapsed().as_micros() as u64;
                }
            }
        }
        let build_us = build_started.elapsed().as_micros() as u64;
        self.last_frame_build_ms = build_us as f64 / 1000.0;
        // E-mote:帧构建完之后、合成之前推进玩家并取本帧外部画面。
        // 图层的 z/alpha/transform/可见性仍由普通图层路径消费。
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        let emote_ext = self.update_emote(&frame, now_ms);
        #[cfg(not(all(feature = "emote", not(target_arch = "wasm32"))))]
        let emote_ext = EmoteExternals::default();
        let emote_external = {
            #[cfg(feature = "backend-wgpu")]
            {
                if !emote_ext.gpu.is_empty() {
                    Some(RenderExternal::Wgpu(&emote_ext.gpu))
                } else {
                    None
                }
            }
            #[cfg(not(feature = "backend-wgpu"))]
            {
                None
            }
        };
        let tick_ms = tick_started.elapsed().as_secs_f64() * 1000.0;
        if probe_tick {
            self.last_tick_phases = TickPhases {
                vm_us: t_vm.as_micros() as u64,
                preload_us: (t_after_preload - t_vm).as_micros() as u64,
                movie_us: (t_after_movie - t_after_preload).as_micros() as u64,
                text_us: (t_after_text - t_after_movie).as_micros() as u64,
                gfx_frame_us,
                root_compose_us,
                prune_us,
                build_us,
                total_us: (tick_ms * 1000.0) as u64,
                commands: commands_pumped,
            };
        }
        if self.opts.tuning.tick_split && tick_ms >= 8.0 {
            log::warn!(
                target: "yu-kernel",
                "[ticksplit] frame={} total={:.1}ms vm={:.1} preload={:.1} movie={:.1} text={:.1} build={:.1} gfx={:.1} root={:.1} prune={:.1} cmds={}",
                self.frame,
                tick_ms,
                t_vm.as_secs_f64() * 1e3,
                (t_after_preload - t_vm).as_secs_f64() * 1e3,
                (t_after_movie - t_after_preload).as_secs_f64() * 1e3,
                (t_after_text - t_after_movie).as_secs_f64() * 1e3,
                self.last_frame_build_ms,
                gfx_frame_us as f64 / 1e3,
                root_compose_us as f64 / 1e3,
                prune_us as f64 / 1e3,
                commands_pumped
            );
        }
        let drawable = frame_has_drawable_output(&frame);
        // 本帧图层/文本引用的资产必须在 render 前已有 CPU 像素:漏过
        // `CG[FILE]` 声明(例如 `CGACT ID2` 首次引用)或刚被预算回收的 key,
        // 若留到 `plan` 里 `resolve_ref` 才解码,就是角色/差分切换的
        // 5–8ms 级尖峰。这里补一次,plan 只做首绘 GPU 上传。
        let sweep_started = Instant::now();
        let mut missing_assets: Vec<Vec<u8>> = Vec::new();
        {
            let mut seen: std::collections::BTreeSet<&[u8]> = std::collections::BTreeSet::new();
            for layer in &frame.layers {
                if layer.emote {
                    continue;
                }
                if let TextureRef::Asset(key) = &layer.texture {
                    if !self.renderer.asset_cached(key) && seen.insert(key.as_slice()) {
                        missing_assets.push(key.clone());
                    }
                }
            }
        }
        if !missing_assets.is_empty() {
            // 优先复用命令时刻 `SurfaceSession` 已解码的 `Arc<Texture>`,
            // 避免同一张 `CG[FILE]` 图在会话/渲染器两套缓存各解码一次
            // (重资源 1800×1100/1920×880 单次 20–60ms)。
            let mut shared_sweep = 0u64;
            let mut remaining = Vec::with_capacity(missing_assets.len());
            if let Some(session) = &self.surface_session {
                let store = session.borrow().store_handle();
                for key in missing_assets.drain(..) {
                    let shared = store.borrow().asset(&key);
                    if let Some(texture) = shared {
                        self.renderer.textures_mut().insert_shared(&key, texture);
                        shared_sweep += 1;
                    } else {
                        remaining.push(key);
                    }
                }
            } else {
                remaining = missing_assets;
            }
            let (assets, errors) = if remaining.is_empty() {
                (shared_sweep, 0)
            } else {
                let (decoded, errors) = self.renderer.preload_assets(&remaining);
                if let Some(session) = &self.surface_session {
                    let store = session.borrow().store_handle();
                    let mut store = store.borrow_mut();
                    for key in &remaining {
                        if let Some(texture) = self.renderer.textures_mut().cached_shared(key) {
                            store.provide_asset_arc(key.clone(), texture);
                        }
                    }
                }
                (shared_sweep + decoded, errors)
            };
            let ms = sweep_started.elapsed().as_secs_f64() * 1000.0;
            self.last_preload_ms += ms;
            self.last_preload_assets += assets;
            self.last_preload_errors += errors;
            if self.opts.tuning.asset_timing {
                log::warn!(
                    target: "yu-engine",
                    "[preload] frame={} sweep={} errors={} ms={:.1}",
                    self.frame.wrapping_add(1),
                    assets,
                    errors,
                    ms
                );
            }
        }

        let render_started = Instant::now();
        // `--no-render`(安卓诊断):完全跳过渲染,复用上一帧的呈现面。
        // 用途:把上屏链路从时序里摘掉,单独验证"卡顿是否由渲染抢 CPU 引起"。
        // 首帧必须真渲染一次,否则后续没有可复用的三元组。
        let (surface, report, screen, rendered_now, direct) = match sink {
            RenderSink::Offscreen => {
                let (surface, report, screen, rendered_now) =
                    if self.opts.render || self.last_render_out.is_none() {
                        let out = self.renderer.render(
                            &frame,
                            emote_external.as_ref(),
                            self.opts.streaming_present,
                        )?;
                        self.last_render_out = Some(out.clone());
                        (out.0, out.1, out.2, true)
                    } else {
                        // `Arc` 克隆是引用计数,不是整帧拷贝。
                        (
                            self.last_render_out
                                .as_ref()
                                .map(|out| out.0.clone())
                                .ok_or_else(|| Failure::runtime("no cached render output"))?,
                            self.last_render_out
                                .as_ref()
                                .map(|out| Arc::clone(&out.1))
                                .ok_or_else(|| Failure::runtime("no cached render output"))?,
                            self.last_render_out.as_ref().and_then(|out| out.2.clone()),
                            false,
                        )
                    };
                (Some(surface), report, screen, rendered_now, false)
            }
            #[cfg(feature = "backend-wgpu")]
            RenderSink::Direct { target, encoder } => {
                let wgpu_externals = match &emote_external {
                    Some(RenderExternal::Wgpu(textures)) => Some(*textures),
                    _ => None,
                };
                self.last_wgpu_externals = wgpu_externals.cloned();
                let out = match &mut self.renderer {
                    Renderer::Wgpu { renderer } => renderer
                        .render_frame_to_target(&frame, wgpu_externals, target, encoder)
                        .map_err(|d| Failure::runtime(format!("wgpu 直出失败: {d}")))?,
                    #[cfg(not(feature = "backend-wgpu"))]
                    Renderer::Unsupported => {
                        return Err(Failure::usage("本构建未启用 backend-wgpu feature"))
                    }
                };
                self.last_render_out = None;
                (
                    None,
                    Arc::new(out.report),
                    Some((0, target.width, target.height)),
                    true,
                    true,
                )
            }
        };
        self.screen_identity = screen;
        self.last_surface_fresh = rendered_now && !direct && !self.opts.streaming_present;
        self.direct_present = direct;
        let render_ms = render_started.elapsed().as_secs_f64() * 1000.0;
        // `SAVE[ID]` 命令时刻直接读 `SurfaceSession` 表面像素,渲染后不再
        // 需要抓帧补账。
        self.last_capture_ms = 0.0;

        let out = FrameReport {
            frame: frame.frame,
            ops: report.ops_total as u32,
            skipped: report.skipped_ops_total,
            executed: report.ops_drawn as u32,
            passes: report.passes as u32,
            layers: report.layers as u32,
            active_layers: report.active_layers as u32,
            visible: report.visible_layers as u32,
            tick_ms,
            render_ms,
            ms: tick_ms + render_ms,
            drawable,
            clock_ms: now_ms,
            lag_ms: self.last_clock_drop_ms,
            commands: u32::try_from(commands_pumped).unwrap_or(u32::MAX),
            sound_decode_ms: sound_stats.tick_decode_us as f64 / 1000.0,
            sound_stream_ms: sound_stats.decode_us as f64 / 1000.0,
            sound_decodes: u32::try_from(sound_stats.full_decodes).unwrap_or(u32::MAX),
            sound_stream_frames: u32::try_from(sound_stats.decoded_frames).unwrap_or(u32::MAX),
            sound_underruns: u32::try_from(sound_stats.underruns).unwrap_or(u32::MAX),
            sound_seeks: u32::try_from(sound_stats.seeks).unwrap_or(u32::MAX),
            sound_slow_seeks: u32::try_from(sound_stats.slow_seeks).unwrap_or(u32::MAX),
        };
        self.accumulate_frame_diags(&frame);
        self.last_frame = Some(frame);
        self.last_surface = surface.as_ref().map(Arc::clone);
        self.last_report = out.clone();
        self.last_render = Some(report);
        push_history(&mut self.tick_history, tick_ms);
        push_history(&mut self.render_history, render_ms);
        Ok(TickOutcome {
            surface,
            report: out,
            direct,
        })
    }

    /// 用给定的输入时间线替换默认空时间线(用例回放)。
    pub fn set_timeline(&mut self, timeline: InputTimeline) {
        self.timeline = timeline;
        self.held.clear();
        self.pressed_for.clear();
        self.deferred_release.clear();
        self.pulses.clear();
    }

    /// 按钮按下/松开;作用于下一个逻辑帧。
    ///
    /// 一次极快的点击(按下与抬起都发生在两次 tick 之间)不能丢:按下会
    /// 记录“将被哪个帧看到”;若抬起早于该帧,抬起延到该帧之后。
    pub fn set_input(&mut self, button: &str, pressed: bool) {
        if pressed {
            self.deferred_release.remove(button);
            if self.held.insert(button.to_string()) {
                self.pressed_for
                    .insert(button.to_string(), self.frame.saturating_add(1));
            }
        } else if let Some(at) = self.pressed_for.get(button).copied() {
            if at >= self.frame.saturating_add(1) {
                // 按下还没被任何 tick 消费 → 至少保证一帧按下。
                self.deferred_release.insert(button.to_string());
                return;
            }
            self.held.remove(button);
            self.pressed_for.remove(button);
        } else {
            self.held.remove(button);
        }
        self.sync_input();
    }

    pub fn set_cursor(&mut self, x: i64, y: i64) {
        self.cursor = (x, y);
        self.sync_input();
    }

    /// 当前脚本可见的光标逻辑坐标(宿主用于把 OS 光标对齐)。
    pub fn cursor(&self) -> (i64, i64) {
        self.cursor
    }

    /// 单帧脉冲(滚轮/单帧点击):只在下一次 tick 生效,随后自动抬起。
    pub fn pulse_input(&mut self, button: &str) {
        self.pulses.insert(button.to_string());
        self.sync_input();
    }

    /// 立即释放所有按钮(窗口失焦/关闭时用;不走“至少一帧”延迟)。
    pub fn release_all_inputs(&mut self) {
        self.held.clear();
        self.pressed_for.clear();
        self.deferred_release.clear();
        self.pulses.clear();
        self.sync_input();
    }

    /// 当前脚本可见的输入设置(MOUSE 光标模式/形状;宿主表现层消费)。
    pub fn input_settings(&self) -> Option<&yu_rt::input::InputSettings> {
        self.vm.as_ref().map(|vm| vm.input_settings())
    }

    /// 主任务已结束(脚本 `END` 或主脚本走完);宿主据此关闭窗口。
    ///
    /// **不要单独用它判“游戏结束”**:555 商业作的 `SYSTEM_START` 主任务
    /// 会在启动定义链结束后自然走完,title/scenario 子任务仍在跑。宿主应
    /// 配合 [`Self::live_tasks`](Self::live_tasks)(或 [`Self::lifecycle`])。
    pub fn main_finished(&self) -> bool {
        self.main_finished
    }

    /// 仍在链上的可调度任务数(主任务之外的 title/scenario 等子任务)。
    #[must_use]
    pub fn live_tasks(&self) -> usize {
        self.vm.as_ref().map_or(0, Vm::live_tasks)
    }

    /// 只读取脚本变量当前值(证据/诊断用;不执行命令、不写状态)。
    pub fn read_variable(
        &self,
        var: yu_rt::value::VarRef,
        indices: &[i64],
    ) -> Option<Result<yu_rt::value::Value, yu_log::Diag>> {
        self.vm.as_ref().map(|vm| vm.store().read(var, indices))
    }

    /// 当前鼠标位置(证据/诊断用)。
    pub fn input_cursor(&self) -> Option<(i64, i64)> {
        self.vm.as_ref().map(|vm| vm.input().cursor())
    }

    /// 当前输入计数器(`@_INP` 同口径;证据/诊断用)。
    pub fn input_inp(&self, index: i64) -> Option<Result<i64, yu_log::Diag>> {
        self.vm.as_ref().map(|vm| vm.input().inp(index))
    }

    /// 当前 VM 时钟 `(now_ms, start_ms)`(证据/诊断用)。
    pub fn vm_time(&self) -> Option<(u32, u32)> {
        self.vm.as_ref().map(|vm| (vm.tick_now_ms(), vm.start_ms()))
    }

    /// 只读系统变量(证据/诊断用)。
    pub fn read_sysvar(
        &self,
        id: u16,
        indices: &[i64],
    ) -> Option<Result<yu_rt::value::Value, yu_log::Diag>> {
        self.vm.as_ref().map(|vm| vm.debug_sysvar(id, indices))
    }

    /// 最近一次全程序 `END` 的 `RESTART` 标志(官方 `[0x80152c]`)。
    ///
    /// 官方在进程收尾时据此用 `CreateProcessA` 重启自身(REA 0x403e78);
    /// 内核不自行重启,宿主决定是否重新拉起进程/重建会话。
    pub fn restart_requested(&self) -> bool {
        self.restart_requested
    }

    /// 会话生命周期(跨平台统一退出信号;见 [`Lifecycle`])。
    ///
    /// 宿主**只该用这一个方法**判断"游戏是否结束":`main_finished()` 与
    /// `restart_requested()` 是它的组成部分,单独用会漏掉其中一种终态。
    #[must_use]
    pub fn lifecycle(&self) -> Lifecycle {
        if self.exited {
            Lifecycle::Exited {
                restart: self.restart_requested,
            }
        } else if self.main_finished && self.live_tasks() == 0 {
            // 主任务走完 ≠ 会话结束:v555 的 `SYSTEM_START` 主任务在启动
            // 定义链结束后自然走完,title/scenario 子任务仍在跑(见
            // [`Self::main_finished`] 的注记)。只有子任务也为 0 才是
            // "已无内容推进"。
            Lifecycle::Finished
        } else {
            Lifecycle::Running
        }
    }

    /// 挂起会话(Android `onPause` / 页面隐藏 / 窗口最小化到托盘)。
    ///
    /// 做两件事:
    /// 1. 丢弃暂停期间的真实时间 —— 恢复后 `tick_realtime` 的增量从 0 起算,
    ///    **不快进**。不这么做时后台放十分钟再回来,第一帧会一次性灌进
    ///    600000ms 的逻辑时间,淡出/补间全部瞬移(脚本按
    ///    `@_OS_TIME` 差值推进)。
    /// 2. 静音音频输出(设备保持打开,恢复即续;不 drop 设备以免
    ///    oboe/AAudio 重建时的路由抖动)。
    ///
    /// 挂起期间宿主**不应**调 `tick`;重复挂起是幂等 no-op。
    pub fn suspend(&mut self) {
        if self.suspended {
            return;
        }
        self.suspended = true;
        self.clock.reset(self.clock_now());
        if let Some(audio) = self.audio.as_mut() {
            // 与 restart 的 boot 期同一套静音路径(槽位置空 = 输出静音)。
            audio.detach();
        }
    }

    /// 恢复会话(与 [`Engine::suspend`] 配对)。未挂起时是 no-op。
    ///
    /// 恢复后声音状态重新挂回音频端口,时钟基准重置为"现在"。
    pub fn resume(&mut self) {
        if !self.suspended {
            return;
        }
        self.suspended = false;
        self.clock.reset(self.clock_now());
        if let Some(sound) = self.sound.clone() {
            if let Some(audio) = self.audio.as_mut() {
                audio.attach(sound);
            }
        }
    }

    /// 当前是否处于挂起状态。
    #[must_use]
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// 脚本执行错误(执行器结束的任务;诊断用)。
    pub fn script_errors(&self) -> Vec<String> {
        self.vm
            .as_ref()
            .map(|vm| vm.script_errors().to_vec())
            .unwrap_or_default()
    }

    /// 取走内核诊断(含 `rt.cmd.unimplemented` 等)。
    pub fn take_diags(&mut self) -> Vec<yu_log::Diag> {
        let mut out = self
            .vm
            .as_mut()
            .map(|vm| vm.take_diags())
            .unwrap_or_default();
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        if let Some(host) = &self.emote {
            out.append(&mut host.borrow_mut().take_diags());
        }
        out
    }

    /// 安装注册表读取宿主(`REGINFO`;桌面宿主持有 Windows 注册表能力)。
    /// 无头/用例不安装 ⇒ 走官方失败默认值,结果确定。
    pub fn set_registry_host(&mut self, host: Box<dyn yu_rt::event::RegistryHost>) {
        if let Some(vm) = self.vm.as_mut() {
            vm.set_registry_host(host);
        }
    }

    /// 宿主窗口的关闭按钮被按下:推 `@_WINDOW_EXEC_CLOSE=1` 给脚本,
    /// 由脚本决定是否 `END`(引擎语义;不直接退出进程)。
    pub fn request_window_close(&mut self) {
        if let Some(vm) = self.vm.as_mut() {
            vm.request_window_close();
        }
    }

    /// 宿主窗口的最小化按钮被按下:推 `@_WINDOW_EXEC_MIN=1` 给脚本
    /// (手册无页,按官方窗口过程 `SC_MINIMIZE` 分支落地;`fixed(no-manual)`)。
    pub fn request_window_minimize(&mut self) {
        if let Some(vm) = self.vm.as_mut() {
            vm.request_window_minimize();
        }
    }

    /// 当前待回答的 DIALOG(内核状态机就绪,Engine 透出;
    /// 宿主呈现并经 [`Engine::answer_dialog`] 回答)。
    pub fn pending_dialogs(&self) -> &[yu_rt::dialog::DialogRequest] {
        match self.vm.as_ref() {
            Some(vm) => vm.pending_dialogs(),
            None => &[],
        }
    }

    /// 回答一条 DIALOG(按钮 1 基;`text` 仅 INPUT 模式,CP932 原始字节;
    /// `LET/LETSTR` 写回由内核完成)。
    pub fn answer_dialog(
        &mut self,
        id: u64,
        button: u8,
        text: Option<&[u8]>,
    ) -> Result<(), yu_log::Diag> {
        match self.vm.as_mut() {
            Some(vm) => vm.answer_dialog(id, button, text),
            None => Err(yu_rt::diag::recoverable(
                yu_rt::code::rt::CMD_SLOT,
                yu_log::Boundary::Script,
                format!("DIALOG#{id} 无法回答:引擎未启动(无 Vm)"),
            )),
        }
    }

    pub fn held_buttons(&self) -> Vec<String> {
        self.held.iter().cloned().collect()
    }

    /// 临时取证:当前文本层 `(原始字节, 控制标志)`。
    ///
    /// `#[doc(hidden)]`,不承诺稳定 API;仅探针
    /// (`examples/probe_dialog_engine`)用于把脚本级“テキスト内部エラー”
    /// 落回 `_TEXT`/`_TEXT_FLAG` 的实际内容。
    #[doc(hidden)]
    pub fn debug_text_state(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        self.vm
            .as_ref()
            .map(|vm| (vm.text_bytes().to_vec(), vm.text_flags()))
    }

    /// 临时取证:按脚本变量 id 读数值(`@` 空间;探针用)。
    #[doc(hidden)]
    pub fn debug_var_int(&self, id: u16) -> Option<i64> {
        self.vm.as_ref().and_then(|vm| {
            vm.store().scalar_int(yu_rt::value::VarRef::new(
                yu_rt::value::VarSpace::At,
                id,
            ))
        })
    }

    /// 临时取证:按脚本变量 id 读字符串/浮点元素的原始值(`$` 空间;探针用)。
    #[doc(hidden)]
    pub fn debug_var_value(&self, id: u16) -> Option<yu_rt::value::Value> {
        self.vm.as_ref().and_then(|vm| {
            let r = yu_rt::value::VarRef::new(yu_rt::value::VarSpace::Dollar, id);
            vm.store().slot(r).and_then(|s| s.data.first().cloned())
        })
    }

    fn sync_input(&mut self) {
        let next = self.frame.saturating_add(1);
        let mut frame =
            InputFrame::new(self.held.iter().cloned()).with_cursor(self.cursor.0, self.cursor.1);
        for button in &self.pulses {
            frame.pulses.insert(button.clone());
        }
        self.timeline.set(next, frame);
    }

    /// 重启:丢 `Vm` + `GfxState`;保留渲染器实例与纹理缓存,但**清空
    /// 取走声音域诊断（`snd.*`）。宿主在脚本执行期产生，调用方负责消费；
    /// 未安装声音宿主时为空。
    pub fn take_sound_diags(&mut self) -> Vec<yu_log::Diag> {
        std::mem::take(&mut self.sound_diags)
    }

    /// 取走存档域诊断(`sv.*`)。
    pub fn take_save_diags(&mut self) -> Vec<yu_log::Diag> {
        self.save_host
            .as_ref()
            .map(|host| {
                host.state()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take_diags()
            })
            .unwrap_or_default()
    }

    ///
    /// `serve` 在没有 `/diag` 订阅者时用这个低成本排空:只清内核/声音
    /// 缓冲,不构造 [`DiagReport`] 的字符串 JSON。
    pub fn drain_diags(&mut self) {
        // Q1 自查(a 类):排空也要留痕——丢了几条必须可回答,
        // 不再无痕丢弃(计数经 [`Engine::diags_drained`] 读出)。
        self.drained_diags += self.take_diags().len() as u64;
        self.drained_diags += self.take_save_diags().len() as u64;
        self.drained_diags += self.sound_diags.len() as u64;
        self.sound_diags.clear();
    }

    /// 无消费者排空的诊断累计条数(serve 状态行/汇总用)。
    pub fn diags_drained(&self) -> u64 {
        self.drained_diags
    }

    /// 声音诊断缓冲被上限截掉的条数(显式计数,不静默丢)。
    pub fn sound_diags_dropped(&self) -> u64 {
        self.sound_diags_dropped
    }

    /// 最后一帧的 gfx 帧诊断(S1:带 `at` 位置;桌面面板/控制台同源消费)。
    pub fn frame_diagnostics(&self) -> Vec<yu_gfx::FrameDiag> {
        self.last_frame
            .as_ref()
            .map(|frame| frame.diagnostics.clone())
            .unwrap_or_default()
    }

    /// 只读访问 gfx 状态(诊断探针:图层表/复制日志/图像日志增长审计)。
    ///
    /// 借用只用于观察;状态写入仍必须经 VM 事件。
    pub fn gfx_state(&self) -> Option<std::cell::Ref<'_, yu_gfx::GfxState>> {
        self.state.as_ref().map(|state| state.borrow())
    }

    /// 全程 gfx 帧诊断累计(跨帧聚合;headless 末尾汇总用)。
    /// 取走即清(与 `take_diags` 同语义);`restart` 时一并清零。
    pub fn take_frame_diag_totals(&mut self) -> Vec<(yu_gfx::FrameDiag, u64)> {
        let totals = std::mem::take(&mut self.frame_diag_totals);
        totals
            .into_iter()
            .map(|((code, command, detail), acc)| {
                (
                    yu_gfx::FrameDiag {
                        code,
                        severity: acc.severity,
                        command,
                        detail,
                        count: 0,
                        at: acc.at,
                        at_more: acc.at_more,
                    },
                    acc.total,
                )
            })
            .collect()
    }

    /// 可听音频位置(毫秒):影片环读头 PTS − 设备输出缓冲。
    ///
    /// 读头 PTS 由 `MovieAudio::audible_pts()` 给出(`end_pts − len/rate`),
    /// 设备回调消费影片环后 `len` 下降,读头自然前进。
    ///
    /// **不能直接拿 `measured` 当显示时钟**:混音线程按 60ms 一块从影片环
    /// 抽数,`measured` 是 60ms 台阶;旧 0.5.7 已经踩过这个坑(一次跳
    /// 3~4 帧)。ffplay 的 audclk 由设备回调按更小缓冲更新,所以能直接
    /// `set_clock`;这里必须用带误差反馈的连续时钟:读头推进时只把误差的
    /// 5% 修回去,失锁 >250ms 才直接对齐。
    fn movie_audible_clock_ms(&mut self, now_ms: u64, playing: bool) -> Option<u64> {
        // ffplay `get_clock`:暂停时直接返回 pts,不做 pts_drift 外推。
        if !playing {
            if let Some((pts, _, raw)) = self.movie_clock {
                self.movie_clock = Some((pts, now_ms, raw));
                return Some(pts.max(0.0) as u64);
            }
            return None;
        }
        let audio_track = self.movie_audio_track;
        let (raw_pts_ms, device_ms) = {
            let sound = self.sound.as_ref()?;
            let state = sound.lock().ok()?;
            let pts = state.movie_audio_audible_pts().map(|pts| pts * 1000.0);
            let device_ms = self
                .audio
                .as_ref()
                .map_or(0, |audio| u64::from(audio.latency_ms()));
            (pts, device_ms)
        };
        // 有音轨但首块 PCM/PTS 还没到:主时钟停在 0,让视频等音频;
        // 退回墙钟会让画面先白跑一段再冻结(issue #5 的启动段回归)。
        let Some(raw_pts_ms) = raw_pts_ms.or(if audio_track { Some(0.0) } else { None }) else {
            return None;
        };
        let measured = (raw_pts_ms - device_ms as f64).max(0.0);
        let Some((pts, at, _raw)) = self.movie_clock else {
            self.movie_clock = Some((measured, now_ms, raw_pts_ms));
            return Some(measured as u64);
        };
        let predicted = pts + now_ms.saturating_sub(at) as f64;
        let error = measured - predicted;
        let next = if error.abs() > 250.0 {
            // 暂停恢复/设备重建:允许一次硬对齐。
            measured
        } else {
            // 5%/tick ≈ 160ms 时间常数,足以抹平 60ms 台阶,又不会长期漂移。
            predicted + error * 0.05
        };
        self.movie_clock = Some((next, now_ms, raw_pts_ms));
        Some(next.max(0.0) as u64)
    }

    /// `MOVIE` 全屏影片:每 tick 从端口取当前帧、注入纹理缓存,并把
    /// **投影尺寸**交给图形域(官方 `0x44b418` 的换算)。
    ///
    /// 官方规则:`目标宽 = SX * 窗口宽 / 影片宽`(缺省 `SX = 影片宽`
    /// ⇒ 铺满窗口),`X/Y` 直接加在客户区原点。
    ///
    /// 播放时钟使用 tick 的 `now_ms`:实时宿主是墙钟毫秒(headless 是
    /// `frame * frame_ms` 的确定性时间轴)。**不能用 `frame * frame_ms`
    /// 代替实时时钟**——60fps 下它每秒只走 960ms,长片会把影片音频环
    /// 抽干,表现为周期性欠载/爆音。
    fn sync_movie_overlay(&mut self, now_ms: u64) {
        /// 影片帧的合成资产 key(每帧覆盖;不进 VFS)。
        const MOVIE_KEY: &[u8] = b":movie/current";
        // 图形状态与影片解码解耦:音频输出(桌面/Android)不应因为
        // `render=false`(VM-only 探针)而停止推进影片时钟。
        let state = self.state.clone();
        // 音频主时钟必须在借用 `vm` 之前算:它要读 `self.sound`/`self.audio`。
        // 可听位置来自影片环读头 PTS(设备回调消费后前进),不是宿主报告的
        // 解码进度;暂停时冻结,不做墙钟外推。
        let playing = self
            .vm
            .as_ref()
            .is_some_and(|vm| vm.movie_state().playing);
        let av_clock = self.movie_audible_clock_ms(now_ms, playing);
        let Some(vm) = self.vm.as_mut() else {
            if let Some(state) = &state {
                state.borrow_mut().set_movie_overlay(None);
            }
            return;
        };
        if !vm.movie_mode() {
            if let Some(state) = &state {
                state.borrow_mut().set_movie_overlay(None);
            }
            return;
        }
        let want_pixels = state.is_some();
        let mut media = None;
        let mut pixels = None;
        if let Some(host) = vm.movie_host_mut() {
            media = host.media_size();
            host.set_av_clock(av_clock);
            // 解码已在后端的独立线程里;这里只取"该显示的那一帧"。
            // `take_frame` 把像素所有权移出(默认实现拷贝),省掉每帧
            // 8.3MB 的 memcpy;无 gfx 时仍要推进显示状态。
            if want_pixels {
                if let Some((width, height, rgba)) = host.take_frame(now_ms) {
                    pixels = Some((width, height, rgba));
                }
            } else {
                let _ = host.frame(now_ms);
            }
        }
        let Some(state) = state else {
            return;
        };
        // 纹理存储会把被替换的旧缓冲还回来(仅当无其它引用):交回后端
        // 的解码线程复用,避免每帧 8.3MB 的分配/释放。
        let mut spare_frame = None;
        if let Some((width, height, rgba)) = pixels {
            let session_rgba = self
                .surface_session
                .as_ref()
                .map(|_| rgba.clone());
            spare_frame = self
                .renderer
                .textures_mut()
                .insert_rgba(MOVIE_KEY, width, height, rgba);
            if let (Some(session), Some(rgba)) = (&self.surface_session, session_rgba) {
                let _ = session
                    .borrow_mut()
                    .insert_rgba(MOVIE_KEY, width, height, rgba);
            }
        }
        let geometry = vm.movie_state().geometry;
        let (win_w, win_h) = (self.viewport.width as f64, self.viewport.height as f64);
        let (movie_w, movie_h) = media.map_or((win_w, win_h), |(w, h)| (w as f64, h as f64));
        // 缺省 SX/SY = 影片原始宽高 ⇒ 满屏(官方缺省值)。
        let sx = if geometry.sx > 0.0 { geometry.sx } else { movie_w };
        let sy = if geometry.sy > 0.0 { geometry.sy } else { movie_h };
        let width = (sx * win_w / movie_w.max(1.0)).round() as i64;
        let height = (sy * win_h / movie_h.max(1.0)).round() as i64;
        let rect = yu_gfx::RectI {
            x: geometry.x.round() as i64,
            y: geometry.y.round() as i64,
            width: width.max(1),
            height: height.max(1),
        };
        state.borrow_mut().set_movie_overlay(Some(yu_gfx::MovieOverlay {
            asset: MOVIE_KEY.to_vec(),
            rect,
        }));
        if let Some(spare) = spare_frame {
            if let Some(host) = vm.movie_host_mut() {
                host.recycle_frame_buffer(spare);
            }
        }
    }

    /// 影片音频:每 tick 从影片端口取 PCM,交给声音域混音。
    ///
    /// 官方音频由系统媒体栈与画面一起播放(`mciSendString`/`IBasicAudio`)。
    /// 内核只交付 PCM;`MOVIE[VOLUME]` 在声音域按 COM/DSBVOLUME 曲线
    /// (振幅 = `(v/256)^2`)应用。换片/`MOVIEEND` 时清空队列,避免上一部
    /// 影片的残留样本串到下一部。
    ///
    /// # 自证日志(2026-11-29,issue #5)
    ///
    /// 「画面正常但全程无声」此前**完全不可观测**:音轨没解出来、样本没
    /// 进混音环、`MOVIE[VOLUME]=0`,三种原因在日志里长得一模一样(都没有
    /// 行)。现在无论成功还是失败都会留下:
    ///
    /// - 换片/开播:`[movie] 音频开播 backend=... 文件=...`(warn);
    /// - 首次拿到样本:`[movie] 音频就绪 <rate>Hz <ch>ch`(warn,每片一次);
    /// - 2 秒仍无任何样本:`[movie] 影片在播但未交付任何音频样本`(warn,每片一次);
    /// - 收尾/换片:`[movie] 音频结束 pushed/played/under/drop`(warn)。
    ///
    /// **一律用 warn,不用 info**:这些行是「有没有声音」的主证据,而用户
    /// 提 issue 时多半跑在发布档(日志门槛 `Warn`)。info 会被 `quiet` 压掉,
    /// 于是又一次「日志里什么都没有」——issue #5 就是这么误判的。
    ///
    /// 正常播放也会打印这几条 —— 只在异常时打印,就无法区分「没问题」和
    /// 「这条路径根本没走到」,而那正是我们上次误判的原因。
    fn sync_movie_audio(&mut self) {
        // 1) 探测:把本 tick 需要的状态与 PCM 一起取出来(VM 借用在此结束,
        //    后面才能访问 `self.sound` 并打日志)。
        let mut buf = std::mem::take(&mut self.movie_audio_buf);
        buf.clear();
        // 影片环剩余空间:只取这么多源帧,避免环满后 `MovieAudio::push`
        // 丢最旧样本、让读头 PTS 前跳(ffplay 队列满时阻塞生产者)。
        let audio_free = self
            .sound
            .as_ref()
            .and_then(|sound| {
                sound
                    .lock()
                    .ok()
                    .map(|state| state.movie_audio_free_frames())
            })
            .unwrap_or(usize::MAX);
        let probe = {
            let Some(vm) = self.vm.as_mut() else {
                self.movie_audio_buf = buf;
                return;
            };
            if !vm.movie_mode() {
                None
            } else {
                let (playing, volume, file, backend) = {
                    let state = vm.movie_state();
                    (
                        state.playing,
                        state.volume,
                        state.file.clone(),
                        // 后端标签是「哪条解码路径真的在跑」的唯一权威来源。
                        vm.movie_host_mut().map_or("none", |host| host.backend_label()),
                    )
                };
                // `take_audio` 会推进后端音频队列,必须每 tick 调,哪怕
                // 声音域没挂载(否则队列会一直涨到上限再丢样本)。
                let info = vm
                    .movie_host_mut()
                    .and_then(|host| host.take_audio_limited(&mut buf, audio_free));
                let written = vm
                    .movie_host_mut()
                    .and_then(|host| host.audio_written_pts());
                Some(Probe {
                    playing,
                    volume,
                    file,
                    backend,
                    info,
                    samples: buf.len(),
                    written,
                })
            }
        };

        // 2) 处理:换片收尾 → 挂载/交付 → 自证日志。
        match probe {
            None => {
                // 退出影片模式(含 `MOVIEEND`):收尾统计 + 清队列。
                self.finish_movie_audio("影片结束");
                self.movie_clock = None;
            }
            Some(probe) => {
                let changed = match (
                    self.movie_audio_file.as_deref(),
                    probe.file.as_deref(),
                ) {
                    (Some(old), Some(new)) => old != new,
                    (None, None) => false,
                    _ => true,
                };
                if changed {
                    // 换片:先把上一部的统计结算掉,再重置本片计数。
                    if self.movie_audio_file.is_some() {
                        self.finish_movie_audio("换片");
                    }
                    self.movie_audio_file = probe.file.clone();
                    self.movie_audio_samples = 0;
                    self.movie_audio_track = false;
                    self.movie_audio_born = false;
                    self.movie_audio_rate_pending = false;
                    self.movie_audio_silent_ticks = 0;
                    self.movie_audio_silent_warned = false;
                    self.movie_clock = None;
                    if let Some(sound) = &self.sound {
                        let mut state = sound.lock().unwrap();
                        state.movie_audio_clear();
                        self.movie_audio_stats_base = state.movie_audio_stats();
                    }
                    // warn:影片音频是「有没有声音」的主证据,必须在发布档
                    // (logcat 门槛 Warn)也能看到。info 会被 quiet 压掉,
                    // 而用户提 issue 时往往就是发布档。
                    //
                    // 同时打**换算后的实际振幅**:官方 COM 路径是
                    // `amplitude = (v/256)^2`(`yu_sound::mixer::volume_gain`)。
                    // 「设置里音量拉满、影片还是小声」的口径就在这里——
                    // 120 对应 22% 振幅,不是 47%。
                    log::warn!(
                        target: "yu-kernel",
                        "[movie] 音频开播 backend={} 文件={} MOVIE[VOLUME]={}(0..256 ⇒ 振幅 {:.0}%)",
                        probe.backend,
                        String::from_utf8_lossy(probe.file.as_deref().unwrap_or(b"?")),
                        probe.volume,
                        100.0 * yu_sound::mixer::volume_gain(probe.volume),
                    );
                }
                // 交付量必须在**声音域之外**统计:它是「后端到底出没出数据」
                // 的唯一证据,不该因为 `os_sound=false` 就归零。
                // 旧实现把累加写在 `if let Some(sound)` 里,于是 `--no-sound`
                // 下收尾恒报「全程未交付任何音频样本」。
                if probe.info.is_some() && probe.samples > 0 {
                    self.movie_audio_samples += probe.samples as u64;
                }
                if let Some(sound) = &self.sound {
                    let mut state = sound.lock().unwrap();
                    // `info` 存在 = 后端有一条**可用**音轨(解码器已开)。
                    // `samples` 为 0 只说明这一 tick 还没解出帧,不代表无声。
                    if let Some(info) = probe.info {
                        self.movie_audio_track = true;
                        state.movie_audio_set_playing(probe.playing);
                        state.movie_audio_set_volume(probe.volume);
                        if probe.samples > 0 {
                            state.movie_audio_push_with_pts(info, &buf, probe.written);
                            if !self.movie_audio_born {
                                // 源 ↔ 设备采样率必须同一行:两者不等即在重采样,
                                // 这是「同一部片有人有声音有人没有」的头号嫌疑
                                // (issue #5:48000 源 / 44100 设备)。
                                let (src, out) = state.movie_audio_rates();
                                if out > 0 {
                                    // 设备率已知 → 这条才是完整的判据行。
                                    self.movie_audio_born = true;
                                    let resample = if src == out { "直通" } else { "重采样" };
                                    log::warn!(
                                        target: "yu-kernel",
                                        "[movie] 音频就绪 {}Hz {}ch → 设备 {}Hz({resample}, 首块 {} 个 i16)",
                                        info.sample_rate,
                                        info.channels,
                                        out,
                                        probe.samples,
                                    );
                                } else if !self.movie_audio_rate_pending {
                                    // 设备率还未知(混音线程尚未回调过一次)。
                                    // **不打误导行**:实测打出来是
                                    // `设备 0Hz(设备率未知)`,而那行永远不会被
                                    // 后续修正。先记一句「等设备率」,下一 tick
                                    // 再试(设备回调 5ms 一轮,最多晚一帧)。
                                    self.movie_audio_rate_pending = true;
                                    log::warn!(
                                        target: "yu-kernel",
                                        "[movie] 音频就绪 {}Hz {}ch(设备采样率待首次混音回调)",
                                        info.sample_rate,
                                        info.channels,
                                    );
                                }
                            }
                        }
                    } else if !probe.playing {
                        state.movie_audio_set_playing(false);
                    }
                }
                // 「在播但一个样本都没拿到」:2 秒后告警一次。
                //
                // 这才是「画面正常、全程无声」的实际判据:不看后端有没有
                // 报出可用音轨(`info`),只看**有没有真的交付样本**。
                // 两种常见形态都落在这里:
                // - `info=None`  → 音轨没解出来(解码器缺失/预检失败);
                // - `info=Some` + 零样本 → 解码器开了但不出数据。
                // 只判 `info.is_none()` 会漏掉后者,而后者同样无声。
                if probe.playing && self.movie_audio_samples == 0 {
                    self.movie_audio_silent_ticks = self.movie_audio_silent_ticks.saturating_add(1);
                    if self.movie_audio_silent_ticks >= 120 && !self.movie_audio_silent_warned {
                        self.movie_audio_silent_warned = true;
                        log::warn!(
                            target: "yu-kernel",
                            "[movie] 影片在播但未交付任何音频样本(backend={}, 音轨={}, 已过 {} tick):\
                             该片将无声。若音轨=unavailable,查 [movie] 音轨预检/解码器行;\
                             若后端=none,查外置/内置选择日志",
                            probe.backend,
                            if probe.info.is_some() {
                                "已选中但无数据"
                            } else {
                                "unavailable"
                            },
                            self.movie_audio_silent_ticks,
                        );
                    }
                }
            }
        }
        self.movie_audio_buf = buf;
    }

    /// 结算当前影片的音频统计并清空队列(`MOVIEEND`/换片/重启)。
    ///
    /// `reason` 进日志,便于区分是「片子放完了」还是「被换片打断」。
    ///
    /// 本函数也会从 [`Drop`] 调用(用户直接退游戏时没有 `MOVIEEND`),
    /// 所以**不能** `unwrap()` 互斥锁:Drop 期 panic 会直接 abort,
    /// 把整份日志的收尾行一起带走。中毒时取回内值继续记账(与宿主
    /// 音频线程同一纪律)。
    fn finish_movie_audio(&mut self, reason: &str) {
        if self.movie_audio_file.take().is_none() {
            return;
        }
        // 采样率快照必须在 `movie_audio_clear()` 之前取 —— clear 会把
        // `rate`/`out_rate` 归零,之后就查不出「这段有没有在重采样」了。
        let (src_rate, out_rate) = self
            .sound
            .as_ref()
            .map(|sound| match sound.lock() {
                Ok(state) => state.movie_audio_rates(),
                Err(poisoned) => poisoned.into_inner().movie_audio_rates(),
            })
            .unwrap_or((0, 0));
        let ended = if let Some(sound) = &self.sound {
            let mut guard = match sound.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let state = &mut *guard;
            let stats = state.movie_audio_stats();
            let base = self.movie_audio_stats_base;
            state.movie_audio_clear();
            Some(MovieAudioDelta {
                pushed: stats.pushed_frames.saturating_sub(base.pushed_frames),
                played: stats.played_frames.saturating_sub(base.played_frames),
                dropped: stats.dropped_frames.saturating_sub(base.dropped_frames),
                underrun: stats.underrun_frames.saturating_sub(base.underrun_frames),
            })
        } else {
            None
        };
        // 交付量按 i16 计,换算成帧(立体声)更直观;两者都写,免去心算。
        let frames = self.movie_audio_samples / 2;
        // 判据用 **`movie_audio_samples`**(后端真实交付量),不是
        // `ended` 是否为 `Some`。`ended` 是混音侧计数,声音域没挂载
        // (`os_sound=false` / `--no-sound`)时恒为 `None`,旧写法会把
        // 「交付了 3 万帧但没挂混音」误报成「全程未交付」。
        match (ended, frames > 0) {
            (Some(delta), true) => log::warn!(
                target: "yu-kernel",
                "[movie] 音频结束({reason}): 交付 {} 帧,混音 pushed={} played={} under={} drop={}, 源={}Hz 设备={}Hz",
                frames,
                delta.pushed,
                delta.played,
                delta.underrun,
                delta.dropped,
                src_rate,
                out_rate,
            ),
            // 交付了样本但混音域没挂载:如实报告「交付量」,不下无声结论。
            (None, true) => log::warn!(
                target: "yu-kernel",
                "[movie] 音频结束({reason}): 交付 {} 帧(声音域未挂载,无混音侧计数), 源={}Hz 设备={}Hz",
                frames,
                src_rate,
                out_rate,
            ),
            // 一个样本都没交付 —— 这才是「画面正常、全程无声」。
            _ => log::warn!(
                target: "yu-kernel",
                "[movie] 音频结束({reason}): **全程未交付任何音频样本**(本片无声);\
                 混音侧无数据(源={}Hz 设备={}Hz)。查 [movie] 音轨预检/解码器行",
                src_rate,
                out_rate,
            ),
        }
        self.movie_audio_samples = 0;
        self.movie_audio_track = false;
        self.movie_audio_born = false;
        self.movie_audio_rate_pending = false;
        self.movie_audio_silent_ticks = 0;
        self.movie_audio_silent_warned = false;
    }

    fn accumulate_frame_diags(&mut self, frame: &CompositorFrame) {
        for d in &frame.diagnostics {
            let acc = self
                .frame_diag_totals
                .entry((d.code.clone(), d.command.clone(), d.detail.clone()))
                .or_insert(FrameDiagTotal {
                    severity: d.severity,
                    total: 0,
                    at: Vec::new(),
                    at_more: 0,
                });
            acc.total += d.count as u64;
            for at in &d.at {
                if acc.at.contains(at) {
                    continue;
                }
                if acc.at.len() < yu_gfx::MAX_FRAME_AT {
                    acc.at.push(at.clone());
                } else {
                    acc.at_more += 1;
                }
            }
        }
    }

    /// 统一诊断 drain(egui/诊断面板用)。
    ///
    /// 一次调用取走:内核诊断(挂号/未实现,`Vm::take_diags`)、等待任务
    /// 列表(WAIT/文本等待/停用)、未实现命令挂号表、脚本错误、声音层
    /// 计数与存档域计数。**drain 语义**:诊断取走后不再重复出现;任务
    /// 列表/挂号表/计数是快照,可反复取。
    pub fn take_diag_report(&mut self) -> DiagReport {
        let mut diags = self.take_diags();
        // 三路诊断合一:内核 + 存档域 + 声音域。
        diags.extend(self.take_save_diags());
        diags.extend(self.take_sound_diags());
        let mut report = DiagReport {
            frame: self.frame,
            diags,
            sound_diags_dropped: self.sound_diags_dropped,
            ..DiagReport::default()
        };
        if let Some(vm) = self.vm.as_ref() {
            report.script_errors = vm.script_errors().to_vec();
            report.unimplemented_cmds = vm
                .unimplemented_cmds()
                .iter()
                .map(|(name, hits)| (name.clone(), *hits))
                .collect();
            for node in vm.scheduler().nodes() {
                let waiting = node.wait_frames > 0 || node.deadline_ms.is_some() || node.text_rest;
                if waiting {
                    report.waiting_tasks.push(WaitingTask {
                        id: node.id.to_string(),
                        main: node.main,
                        script: node.script_id,
                        pc: node.pc,
                        wait_frames: node.wait_frames,
                        deadline_ms: node.deadline_ms,
                        text_rest: node.text_rest,
                        enabled: node.enabled,
                    });
                }
            }
        }
        report.sound_layers = self.sound_layers();
        if let Some(snapshot) = self.save_snapshot() {
            report.save_slots = snapshot.slots.len();
            report.save_reservations = snapshot.reservations.len();
            report.save_calls = snapshot.save_calls;
            report.load_calls = snapshot.load_calls;
            report.saveend_calls = snapshot.saveend_calls;
            report.fileact_calls = snapshot.fileact_calls;
        }
        report
    }

    /// 存档域状态快照(槽表 + 预约 + 计数;确定性,用例/诊断用)。
    pub fn save_snapshot(&self) -> Option<yu_save::SaveSnapshot> {
        self.save_host.as_ref().map(|host| {
            host.state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .snapshot()
        })
    }

    /// 当前声音层快照（真实语料验证/诊断用）。
    /// 开始抓取混音输出(诊断;最多 `samples` 个交错样本)。
    pub fn start_audio_capture(&self, samples: usize) {
        if let Some(sound) = &self.sound {
            if let Ok(state) = sound.lock() {
                let _ = state.start_debug_capture(samples);
            }
        }
    }

    /// 取走抓到的混音样本。
    #[must_use]
    pub fn take_audio_capture(&self) -> Option<Vec<f32>> {
        self.sound.as_ref().and_then(|sound| {
            sound
                .lock()
                .ok()
                .and_then(|state| state.take_debug_capture())
        })
    }

    /// 累计被硬削波(超出 ±1.0)的声音样本数。
    ///
    /// 非零 = 混音增益结构过量。听感是刺耳爆音,但成因与欠载/解码失败
    /// 完全不同 —— 分开暴露才能判断该调增益还是修调度。
    #[must_use]
    pub fn sound_clipped_samples(&self) -> u64 {
        self.sound
            .as_ref()
            .and_then(|sound| sound.lock().ok().map(|state| state.clipped_samples()))
            .unwrap_or(0)
    }

    /// 硬实时路径「源窗口未就绪 ⇒ 整块静音」的累计样本数。
    ///
    /// 与削波、设备侧断供并列,是爆音归因的三个不同类别之一。
    #[must_use]
    pub fn sound_rt_silence_samples(&self) -> u64 {
        self.sound
            .as_ref()
            .and_then(|sound| sound.lock().ok().map(|state| state.rt_silence_samples()))
            .unwrap_or(0)
    }

    /// 影片音频环的累计统计(`pushed/played/dropped/underrun` 帧数)。
    ///
    /// `dropped > 0` = 环满丢帧(影片时钟快于设备);`underrun > 0` = 环被
    /// 抽干(影片时钟慢于设备)。两者都会造成爆音/断续,和混音削波是
    /// 不同类别。
    #[must_use]
    pub fn movie_audio_stats(&self) -> Option<yu_sound::movie::MovieAudioStats> {
        self.sound
            .as_ref()
            .and_then(|sound| sound.lock().ok().map(|state| state.movie_audio_stats()))
    }

    /// 硬实时路径逐帧落到窗口外而跳过的累计样本数。
    #[must_use]
    pub fn sound_rt_miss_samples(&self) -> u64 {
        self.sound
            .as_ref()
            .and_then(|sound| sound.lock().ok().map(|state| state.rt_miss_samples()))
            .unwrap_or(0)
    }

    pub fn sound_snapshot(&self) -> Vec<yu_sound::state::SoundSnapshot> {
        self.sound
            .as_ref()
            .map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .snapshot()
            })
            .unwrap_or_default()
    }

    /// 当前声音层数（测试/诊断用）。
    pub fn sound_layers(&self) -> usize {
        self.sound
            .as_ref()
            .map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .layers_len()
            })
            .unwrap_or(0)
    }

    /// 按执行次数排序的命令名(宿主诊断用)。
    pub fn top_commands(&self, limit: usize) -> Vec<(String, u64)> {
        self.vm
            .as_ref()
            .map(|vm| vm.top_commands(limit))
            .unwrap_or_default()
    }

    /// 开关逐命令耗时采样(默认关;宿主 `--profile-frames` 用)。
    /// 命令计时采样率(诊断;`1` = 逐条计时)。
    pub fn set_command_profile_sample(&mut self, sample: u64) {
        if let Some(vm) = self.vm.as_mut() {
            vm.set_command_profile_sample(sample);
        }
    }

    pub fn set_command_profile(&mut self, on: bool) {
        if let Some(vm) = self.vm.as_mut() {
            vm.set_command_profile(on);
        }
    }

    /// 只开启/关闭诊断计数(命令频度/plan 步数/VARACT 统计;不做计时采样)。
    pub fn set_command_hit_counters(&mut self, on: bool) {
        if let Some(vm) = self.vm.as_mut() {
            vm.set_command_hit_counters(on);
        }
    }

    /// 本帧各命令执行次数(与上次调用成对;宿主长帧取证用)。
    pub fn take_command_hit_deltas(&mut self) -> Vec<(u8, u64)> {
        self.vm
            .as_mut()
            .map(|vm| vm.take_command_hit_deltas())
            .unwrap_or_default()
    }

    /// opcode → 命令名(诊断)。
    pub fn command_name(&self, opcode: u8) -> String {
        self.vm
            .as_ref()
            .map(|vm| vm.command_name(opcode))
            .unwrap_or_else(|| format!("#{opcode}"))
    }

    /// 最近一条已执行命令的落点(脚本显示名、pc、任务名;长帧取证)。
    pub fn current_position(&self) -> Option<(String, u32, String)> {
        self.vm.as_ref().map(|vm| vm.current_position())
    }

    /// 清空命令耗时采样窗口(宿主逐帧调用;见 `Vm::reset_command_profile`)。
    pub fn reset_command_profile(&mut self) {
        if let Some(vm) = self.vm.as_mut() {
            vm.reset_command_profile();
        }
    }

    /// 取走命令耗时采样窗口(按累计纳秒降序;见 `Vm::take_command_profile`)。
    pub fn take_command_profile(&mut self, limit: usize) -> (Vec<(String, u64, u64)>, u64) {
        self.vm
            .as_mut()
            .map(|vm| vm.take_command_profile(limit))
            .unwrap_or_default()
    }

    /// Plan IR 运行分布:`(fast_steps, slow_steps, reference_steps)`。
    pub fn plan_ir_runtime_counts(&self) -> (u64, u64, u64) {
        self.vm
            .as_ref()
            .map(Vm::plan_ir_runtime_counts)
            .unwrap_or((0, 0, 0))
    }

    /// Plan IR 编译期覆盖:按命令名 `(fast, slow, 原因样本)`。
    pub fn plan_ir_coverage(&self) -> Vec<(String, u64, u64, String)> {
        self.vm
            .as_ref()
            .map(Vm::plan_ir_coverage)
            .unwrap_or_default()
    }

    /// `VARACT` 分支取证计数(见 `Vm::varact_stats`)。
    pub fn varact_stats(&self) -> [u64; 6] {
        self.vm
            .as_ref()
            .map(|vm| vm.varact_stats())
            .unwrap_or([0; 6])
    }

    /// 运行时翻译命中统计(`None` = 未装载翻译文件)。
    pub fn translation_stats(&self) -> Option<yu_rt::translation::TranslationStats> {
        self.vm.as_ref().and_then(Vm::translation_stats)
    }

    /// 翻译表规模:`(WORD, 剧本行, GOSUB 调用点)`。
    pub fn translation_counts(&self) -> Option<(usize, usize, usize)> {
        self.vm.as_ref().and_then(Vm::translation_counts)
    }

    /// 取走 `VARACT` 调用点(script/pc),诊断用。
    pub fn take_varact_sites(&mut self, limit: usize) -> Vec<((u32, u32), u64)> {
        self.vm
            .as_mut()
            .map(|vm| vm.take_varact_sites(limit))
            .unwrap_or_default()
    }

    /// 脚本号 → 显示路径(诊断用)。
    pub fn script_name(&self, script: u32) -> String {
        self.vm
            .as_ref()
            .map(|vm| vm.script_name(script))
            .unwrap_or_else(|| format!("s{script}"))
    }

    /// 脚本 pc → 源码行(诊断用)。
    pub fn script_position(&self, script: u32, pc: u32) -> Option<u32> {
        self.vm
            .as_ref()
            .and_then(|vm| vm.script_position(script, pc))
    }

    /// 诊断:所有任务节点 `(id, script, pc, wait_frames, enabled, active)`。
    pub fn debug_tasks(&self) -> Vec<(String, String, u32, u32, bool, bool)> {
        self.vm
            .as_ref()
            .map(|vm| {
                let tables = vm.tables();
                vm.scheduler()
                    .nodes()
                    .iter()
                    .map(|node| {
                        (
                            node.id.clone(),
                            tables.script_path(node.script_id),
                            node.pc,
                            node.wait_frames,
                            node.enabled,
                            node.active,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 取走命令调用点采样(见 `Vm::take_profile_sites`)。
    pub fn take_profile_sites(&mut self, limit: usize) -> Vec<(String, u32, u32, u64)> {
        self.vm
            .as_mut()
            .map(|vm| vm.take_profile_sites(limit))
            .unwrap_or_default()
    }

    /// `VARACT` 字符串子操作计数与源字节总量(诊断用)。
    pub fn varact_op_stats(&self) -> ([u64; 8], u64) {
        self.vm
            .as_ref()
            .map(|vm| vm.varact_op_stats())
            .unwrap_or(([0; 8], 0))
    }

    /// 跨帧渲染状态**(后缓冲/快照/离屏目标/加工缓存;DIV-HOST-001)。
    ///
    /// 新 `GfxState` 的 `CopyId` 从 0 重新分配,旧快照若残留会让新复制命中
    /// 同 id 的旧纹理(冻结早退)而拿到重启前的像素。
    pub fn restart(&mut self) -> CliResult<()> {
        self.vm = None;
        self.state = None;
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        {
            self.emote = None;
        }
        self.timeline = InputTimeline::new();
        self.held.clear();
        self.pressed_for.clear();
        self.deferred_release.clear();
        self.pulses.clear();
        self.cursor = (0, 0);
        self.frame = 0;
        self.main_finished = false;
        self.restart_requested = false;
        self.exited = false;
        self.suspended = false;
        self.last_frame = None;
        self.last_surface = None;
        self.last_surface_fresh = false;
        self.last_render_out = None;
        self.direct_present = false;
        self.screen_identity = None;
        self.text_applied = 0;
        self.text_page_seq = 0;
        self.text_layer_seq.clear();
        self.last_report = FrameReport::empty(0);
        self.last_render = None;
        self.last_capture_ms = 0.0;
        self.last_frame_build_ms = 0.0;
        self.last_preload_ms = 0.0;
        self.last_preload_assets = 0;
        self.last_preload_errors = 0;
        self.tick_history.clear();
        self.render_history.clear();
        self.events_drained = 0;
        self.sound_diags.clear();
        self.sound_diags_dropped = 0;
        self.drained_diags = 0;
        self.frame_diag_totals.clear();
        if let Some(audio) = &mut self.audio {
            audio.detach();
        }
        let started = Instant::now();
        // 身份(游戏名/版本/图标)只随工程数据变化,重启沿用旧值:
        // 重新跑一遍 exe 图标解码(最大 64MB 读盘)对重启没有意义,所以
        // 重启轮把 `with_icon` 关掉(身份字段本身不覆盖)。
        let mut restart_opts = self.opts.clone();
        restart_opts.with_icon = false;
        let BootBundle {
            vm,
            state,
            sound,
            save_host,
            viewport,
            probe_order,
            capture_bridge,
            surface_session,
            vm_boot_ms,
            boot_rest_ms,
            ..
        } = boot(&self.project, &restart_opts)?;
        self.boot_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.startup_timings.boot_tables_ms = vm_boot_ms;
        self.startup_timings.boot_rest_ms = boot_rest_ms;
        self.last_tick_phases = TickPhases::default();
        self.surface_session = surface_session;
        if let Some(session) = &self.surface_session {
            #[cfg(feature = "backend-wgpu")]
            if let Renderer::Wgpu { renderer } = &mut self.renderer {
                renderer.set_surface_store(session.borrow().store_handle());
            }
        }
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        let emote_state = Rc::clone(&state);
        self.vm = Some(vm);
        self.state = Some(state);
        #[cfg(all(feature = "emote", not(target_arch = "wasm32")))]
        {
            self.emote = build_emote_host(&self.renderer, &self.opts, viewport, probe_order)
                .filter(|host| {
                    install_emote_host(
                        self.vm.as_mut().expect("vm restored"),
                        &emote_state,
                        &self.project,
                        host,
                    )
                });
        }
        self.sound = sound;
        self.movie_audio_file = None;
        self.movie_audio_buf.clear();
        self.movie_audio_samples = 0;
        self.movie_audio_track = false;
        self.movie_audio_born = false;
        self.movie_audio_silent_ticks = 0;
        self.movie_audio_stats_base = yu_sound::movie::MovieAudioStats::default();
        self.movie_audio_silent_warned = false;
        self.save_host = save_host;
        self.capture_bridge = capture_bridge;
        if let (Some(audio), Some(sound)) = (&mut self.audio, &self.sound) {
            audio.attach(Arc::clone(sound));
        }
        self.viewport = viewport;
        self.renderer.reset();
        // 时钟在 boot **之后**归零:否则重启后的第一帧 delta 会把 boot 时间
        // (可能数百 ms~秒级)算进脚本的 `_OS_TIME`,开场地一次淡出直接被跳过。
        self.clock = RealtimeClock::new(self.clock_now());
        self.last_clock_drop_ms = 0;
        Ok(())
    }

    pub fn write_png(&self, path: &std::path::Path) -> CliResult<usize> {
        let surface = self
            .last_surface
            .as_deref()
            .ok_or_else(|| Failure::runtime("没有可写的帧"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Failure::runtime(format!("创建 {} 失败: {e}", parent.display())))?;
        }
        let bytes =
            png::png_bytes(surface).map_err(|e| Failure::runtime(format!("PNG 编码失败: {e}")))?;
        std::fs::write(path, &bytes)
            .map_err(|e| Failure::runtime(format!("写 {} 失败: {e}", path.display())))?;
        Ok(bytes.len())
    }

    /// 把**当前帧已物化**的立绘层逐个读回写 PNG(`<dir>/layers/`)。
    ///
    /// 分块定位用:立绘是「基图 + 一串 `CGACT` 加工」合成出来的,肉眼看
    /// 最终画面只能判断"这块脏了",看不出是**哪一层/哪一步**脏。这里把
    /// 每一层的实际表面单独落盘,文件名 = 层名(非法字符替换为 `_`)。
    ///
    /// `filter` 对层名做子串匹配(空 = 全部)。返回写出的文件数。
    ///
    /// 低频路径:逐层全量读回 GPU 纹理并同步等待,只在人工取证时调用。
    #[cfg(feature = "backend-wgpu")]
    pub fn dump_layers(&mut self, dir: &std::path::Path, filter: &str) -> CliResult<usize> {
        let out_dir = dir.join("layers");
        std::fs::create_dir_all(&out_dir)
            .map_err(|e| Failure::runtime(format!("创建 {} 失败: {e}", out_dir.display())))?;
        let mut failures: Vec<String> = Vec::new();
        let count = {
            #[cfg(feature = "backend-wgpu")]
            let Renderer::Wgpu { renderer, .. } = &mut self.renderer else {
                return Err(Failure::runtime("图层导出只支持 wgpu 后端"));
            };
            #[cfg(not(feature = "backend-wgpu"))]
            return Err(Failure::runtime("图层导出只支持 wgpu 后端"));
            renderer
                .dump_layers(filter, |name, surface| {
                    let safe: String = name
                        .chars()
                        .map(|c| match c {
                            '/' | ':' | '\\' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                            other => other,
                        })
                        .collect();
                    let path = out_dir.join(format!("{safe}.png"));
                    if let Err(error) = yu_render_core::png::write_png(&path, surface) {
                        failures.push(format!("{}: {error}", path.display()));
                    }
                })
                .map_err(|d| Failure::runtime(format!("读回图层失败: {d}")))?
        };
        if let Some(first) = failures.first() {
            return Err(Failure::runtime(format!(
                "{} 个图层写盘失败(首个: {first})",
                failures.len()
            )));
        }
        Ok(count)
    }

    /// 立绘层的**实际表面尺寸**(`层名 → (宽,高)`),只含已物化的层。
    ///
    /// 诊断用:立绘基图是 `solid1x1`、像素靠加工链产出时,层表面一旦退化成
    /// 1×1(或极小),该层就"闪一下没了",而 `render_ms`/帧报告完全看不出来
    /// —— 它只是个画不出来的 1×1 quad。这里把真实尺寸暴露给宿主做逐帧判异。
    #[cfg(feature = "backend-wgpu")]
    pub fn sprite_surface_sizes(&self) -> Vec<(String, u32, u32)> {
        #[cfg(feature = "backend-wgpu")]
        let Renderer::Wgpu { renderer, .. } = &self.renderer else {
            return Vec::new();
        };
        #[cfg(not(feature = "backend-wgpu"))]
        return Vec::new();
        renderer
            .materialized_layer_sizes()
            .into_iter()
            .filter(|(name, _, _)| name.contains("SPL"))
            .collect()
    }

    /// 全量渲染资源计数(诊断;soft 后端为 `None`)。
    ///
    /// 一次给齐「会不会越来越卡」需要的所有计数 —— 新建/复用/归还的层表面、
    /// 重采样次数、池占用、合成目标/离屏/快照、显存总量。
    pub fn render_resource_snapshot(&self) -> Option<String> {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer, .. } => Some(renderer.resource_snapshot()),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    /// 冻结快照的**当前数量**(诊断;soft 后端为 `None`)。
    pub fn snapshot_count(&self) -> Option<usize> {
        self.gpu_resource_counts().map(|(_, _, snapshots)| snapshots)
    }

    /// 流式呈现的屏幕纹理身份:`(代际 id, 宽, 高)`。
    ///
    /// 宿主以该三元组为键缓存视图/bind group,直采引擎屏幕纹理呈现;
    /// 软后端或尚未渲染过 = `None`(宿主退回 `last_surface` 上传)。
    pub fn screen_handle(&self) -> Option<(u64, u32, u32)> {
        self.screen_identity
    }

    /// 当前屏幕纹理本体(流式呈现直采用)。
    ///
    /// 队列提交顺序保证「上一提交的采样 < 下一提交的写入」,跨提交
    /// 采样安全。
    #[cfg(feature = "backend-wgpu")]
    pub fn screen_texture(&self) -> Option<(u64, u32, u32, &wgpu::Texture)> {
        match &self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer, .. } => {
                let (id, w, h, texture) = renderer.screen_target()?;
                Some((id, w, h, texture))
            }
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        }
    }

    /// 暂停/冻结/窗口重绘:把最近一次直出帧的 screen pass 重新编码进给定目标
    /// (不推进 VM、不读回 CPU)。
    #[cfg(feature = "backend-wgpu")]
    pub fn encode_last_frame_to_target(
        &mut self,
        target: &DirectRenderTarget<'_>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> CliResult<()> {
        let frame = self
            .last_frame
            .as_ref()
            .cloned()
            .ok_or_else(|| Failure::runtime("没有可直出的帧"))?;
        let externals = self.last_wgpu_externals.clone();
        match &mut self.renderer {
            Renderer::Wgpu { renderer } => renderer
                .render_frame_to_target(&frame, externals.as_ref(), target, encoder)
                .map_err(|d| Failure::runtime(format!("wgpu 直出重绘失败: {d}")))?,
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => {
                return Err(Failure::usage("本构建未启用 backend-wgpu feature"))
            }
        };
        Ok(())
    }

    /// 同步读回当前屏幕纹理到 `last_surface`(流式模式下 `last_surface`
    /// 是上一帧后缓冲;`--shot` 前先刷新,保证末帧精确)。
    pub fn refresh_screen_surface(&mut self) -> CliResult<()> {
        // 桌面直出帧没有内部 screen target;按需把最近一帧离屏重绘并读回。
        if self.direct_present {
            if let Some(frame) = self.last_frame.clone() {
                let externals = {
                    #[cfg(feature = "backend-wgpu")]
                    {
                        self.last_wgpu_externals.clone()
                    }
                    #[cfg(not(feature = "backend-wgpu"))]
                    {
                        None
                    }
                };
                match &mut self.renderer {
                    #[cfg(feature = "backend-wgpu")]
                    Renderer::Wgpu { renderer } => {
                        let out = renderer
                            .render_frame_sync_with_externals(&frame, externals.as_ref())
                            .map_err(|d| Failure::runtime(format!("直出帧按需读回失败: {d}")))?;
                        self.last_surface = Some(out.surface);
                        self.last_surface_fresh = true;
                        return Ok(());
                    }
                    #[cfg(not(feature = "backend-wgpu"))]
                    Renderer::Unsupported => {}
                }
                let _ = externals;
            }
        }
        let fresh = match &mut self.renderer {
            #[cfg(feature = "backend-wgpu")]
            Renderer::Wgpu { renderer, .. } => Some(
                renderer
                    .read_screen_now()
                    .map_err(|d| Failure::runtime(format!("读回屏幕失败: {d}")))?,
            ),
            #[cfg(not(feature = "backend-wgpu"))]
            Renderer::Unsupported => None,
        };
        if let Some(surface) = fresh {
            self.last_surface = Some(Arc::new(surface));
            self.last_surface_fresh = true;
        }
        Ok(())
    }
}

/// 引擎销毁时的影片音频收尾。
///
/// 用户直接退游戏(`onDestroy` / 关窗 / 杀进程前一刻)时**没有 `MOVIEEND`**,
/// 于是 `sync_movie_audio` 的收尾分支永远不会跑 —— 日志里只有「音频开播」
/// 和「音频就绪」,**没有结束结算**,看起来像「播到一半断了」。
///
/// 实测 2026-11-29:第二次播 OP 中途退出,日志停在 `音频就绪`,
/// 无法判断到底是没声音、还是用户自己退的。这里补一条 `Drop` 收尾行,
/// 用 `(进程退出)` 作为 reason 与正常的「影片结束」区分。
impl Drop for Engine {
    fn drop(&mut self) {
        self.finish_movie_audio("进程退出");
        // 收尾行必须落盘:退出路径上的 Flush 由宿主做,但 Drop 可能发生在
        // 宿主 flush 之后(会话从 thread_local 里 take 出去再析构)。
        // 这里主动刷一次,保证最后一条 `[movie]` 不丢。
        log::logger().flush();
    }
}

/// 声音装载器：把工程数据源（data.ypf 或散盘 data/）接到 `yu-sound`。
///
/// 扩展名探测序由 `yu-sound` 驱动（(无扩展名)→.OGG→.WAV）；本适配器只回答
/// “存在/读取”，不认识 ypf。
struct VfsSoundLoader {
    source: Box<dyn yu_vfs::DataSource>,
}

impl SoundLoader for VfsSoundLoader {
    fn load(&self, name: &[u8]) -> Result<Option<Vec<u8>>, yu_log::Diag> {
        let key = yu_vfs::LookupKey::new(name, CODEC).map_err(|d| {
            yu_sound::error::recoverable(
                yu_sound::error::code::FILE_READ,
                format!("声音路径非法: {d}"),
            )
        })?;
        if !self.source.exists(&key) {
            return Ok(None);
        }
        self.source.open(&key).map(Some).map_err(|d| {
            yu_sound::error::recoverable(
                yu_sound::error::code::FILE_READ,
                format!("读取声音文件失败: {d}"),
            )
        })
    }
}

/// 把补丁自带字体落到宿主字体选择上(FONTCHANGER 同型)。
///
/// 优先级:
/// - 宿主没指定字体(`FontChoice::Script`):注入补丁字体并**强制**全部
///   FONT 请求——只设默认会让脚本点名/`FONT NO` 的文本继续用系统字体,
///   载体字就会“一部分乱码”;
/// - 宿主已选的就是同一 family:补注入字节(若缺)并提升为强制;
/// - 宿主选了别的 family **且显式 `--font-lock`**:尊重宿主(诊断用途);
/// - 宿主选了别的 family 但没有锁:补丁字体仍优先——载体字只有它能解码,
///   `fonts/` 自动注入或旧配置不应把可读文本变成错形。
fn apply_patch_font(
    opts: &mut EngineOptions,
    font: &crate::patch::PatchFont,
) -> CliResult<()> {
    let bytes = font.load()?;
    let family = yu_font::families_from_bytes(&bytes)
        .into_iter()
        .next()
        .ok_or_else(|| {
            Failure::runtime(format!(
                "补丁字体 {} 没有可用 family(fontdb 未识别)",
                font.path.display()
            ))
        })?;
    if !font.force {
        // UIF spoof_creation 未开启:资源字体只是“可用”,不覆盖游戏的 face 选择。
        if !font_bytes_has_family(opts, &family) {
            opts.font_bytes.push(bytes);
        }
        log::info!(
            target: "yu-font",
            "[patch] 补丁字体 {} -> family \"{family}\";只加入字体清单(未强制)",
            font.path.display()
        );
        return Ok(());
    }
    match host_font_family(opts) {
        None => {
            let index = opts.font_bytes.len();
            opts.font_bytes.push(bytes);
            opts.font = FontChoice::HostFont(index);
            opts.font_lock = true;
            log::info!(
                target: "yu-font",
                "[patch] 补丁字体 {} -> family \"{family}\";FONTCHANGER 同型,强制全部 FONT 请求",
                font.path.display()
            );
        }
        Some(chosen) if same_font_family(&chosen, &family) => {
            // 宿主按 family 名选了同一字体,但可能只是名字(字体没装/没注入);
            // 补上补丁字体字节,保证强制后一定有 face 可解析。
            if !font_bytes_has_family(opts, &family) {
                opts.font_bytes.push(bytes);
            }
            opts.font_lock = true;
            log::info!(
                target: "yu-font",
                "[patch] 宿主字体 \"{chosen}\" 即补丁字体 \"{family}\";提升为强制全部 FONT 请求"
            );
        }
        Some(chosen) if opts.font_lock => {
            log::warn!(
                target: "yu-font",
                "[patch] 检测到补丁字体 \"{family}\" ({}),但宿主 `--font-lock` 指定了 \
                 \"{chosen}\";保留宿主强制字体(载体字可能显示为错形)",
                font.path.display()
            );
        }
        Some(chosen) => {
            // 未锁的宿主默认/家庭选择不足以解码载体字:补丁字体接管。
            let index = opts.font_bytes.len();
            opts.font_bytes.push(bytes);
            opts.font = FontChoice::HostFont(index);
            opts.font_lock = true;
            log::warn!(
                target: "yu-font",
                "[patch] 宿主字体 \"{chosen}\" 未锁,被补丁字体 \"{family}\" 接管 \
                 ({});要保留宿主字体请加 `--font-lock`/显式锁定",
                font.path.display()
            );
        }
    }
    Ok(())
}

/// 宿主当前选择的字体 family(`Script` = 没有选择)。
fn host_font_family(opts: &EngineOptions) -> Option<String> {
    match &opts.font {
        FontChoice::Script => None,
        FontChoice::Family(name) => Some(name.clone()),
        FontChoice::HostFont(index) => opts
            .font_bytes
            .get(*index)
            .and_then(|bytes| yu_font::families_from_bytes(bytes).into_iter().next()),
    }
}

fn same_font_family(a: &str, b: &str) -> bool {
    yu_font::source::normalize_name(a) == yu_font::source::normalize_name(b)
}

/// 已注入的字体字节里是否已经有该 family。
fn font_bytes_has_family(opts: &EngineOptions, family: &str) -> bool {
    opts.font_bytes.iter().any(|bytes| {
        yu_font::families_from_bytes(bytes)
            .iter()
            .any(|candidate| same_font_family(candidate, family))
    })
}

/// boot 产物:`Vm` + 共享 `GfxState` + 声音/存档域宿主 + 视口 + 纹理探测顺序。
/// boot 的完整产物(VM/GFX/声音/存档 + 宿主需要的显示配置)。
struct BootBundle {
    vm: Vm,
    state: Rc<RefCell<GfxState>>,
    sound: Option<Arc<Mutex<SoundState>>>,
    save_host: Option<SaveHost>,
    viewport: Viewport,
    probe_order: Vec<yu_gfx::ImageFormat>,
    capture_bridge: Option<crate::capture::SharedCapture>,
    identity: crate::identity::Identity,
    /// 显示层 codec 配置(隧道表在渲染器初始化前注入)。
    display: yu_format::text::DisplayConfig,
    /// 补丁自带的重映射字体(FONTCHANGER 同型;渲染器初始化前强制注入)。
    patch_font: Option<crate::patch::PatchFont>,
    /// UIF 数据层配置(窗口标题/对话框变换;无 UIF = None)。
    uif: Option<crate::uif::UifProfile>,
    /// 补丁文本不是 CP932(UIF 载体字除外):首帧前打开逐字形缺字回退。
    font_fallback: bool,
    /// 命令时刻表面会话(CPU 表面像素/文本/读回)。
    surface_session: Option<Rc<RefCell<yu_render_core::surface_session::SurfaceSession>>>,
    /// `Vm::boot_with_aux` 耗时(毫秒;启动分段)。
    vm_boot_ms: f64,
    /// boot 其余阶段耗时(毫秒;启动分段)。
    boot_rest_ms: f64,
}

struct SessionSampler {
    session: Rc<RefCell<yu_render_core::surface_session::SurfaceSession>>,
}

impl TextureSampler for SessionSampler {
    fn size(&mut self, texture: &TextureRef) -> Option<SizeU32> {
        let tex = self.session.borrow_mut().resolve_ref_shared(texture)?;
        Some(SizeU32 {
            width: tex.width,
            height: tex.height,
        })
    }

    fn sample(&mut self, texture: &TextureRef, x: i64, y: i64) -> Option<[u8; 4]> {
        if x < 0 || y < 0 {
            return None;
        }
        let tex = self.session.borrow_mut().resolve_ref_shared(texture)?;
        tex.pixel(x as u32, y as u32)
    }

    fn layer_size(&mut self, id: &yu_gfx::LayerId) -> Option<SizeU32> {
        self.session.borrow_mut().layer_size(id)
    }

    fn sample_layer(&mut self, id: &yu_gfx::LayerId, x: i64, y: i64) -> Option<[u8; 4]> {
        self.session.borrow_mut().sample_layer(id, x, y)
    }
}

/// 解析 MATH3D 位置缩放:显式值优先,否则扫描官方 exe 的构建指纹。
fn resolve_math3d_scale(opts: &EngineOptions, project: &Project) -> f64 {
    if let Some(scale) = opts.math3d_position_scale {
        return scale;
    }
    match crate::math3d_scale::detect(project.root()) {
        Some((scale, path)) => {
            log::info!(
                target: "yu-cli::engine",
                "math3d: 自动识别位置缩放 {scale} ({})",
                path.display()
            );
            scale
        }
        None => 1.0,
    }
}

fn boot(project: &Project, opts: &EngineOptions) -> CliResult<BootBundle> {
    let boot_started = Instant::now();
    // 启动进度:壳轮询 `host_ui::boot_progress_json()` 显示 spinner。
    // Drop 保证成功/失败都会把 active 置 false。
    struct ResetBootProgress;
    impl Drop for ResetBootProgress {
        fn drop(&mut self) {
            crate::host_ui::finish_boot_progress();
        }
    }
    let _boot_progress_reset = ResetBootProgress;
    crate::host_ui::report_boot_progress("project", "读取工程数据…");
    // 存档根(默认可写):缺省 = 工程根
    // `save/`(官方原版已备份至 `save-backup-20261024/`,引擎按语义正常
    // 读写);`--save-root`/用例 = 显式重定向目录。
    //
    // **两种来源都必须实际建目录**:缺省路径不存在时(新工程/目录被清理),
    // `SaveState` 的 SAVE 刷盘与 kidoku 等副档写入会**全部静默失败**,
    // 症状即「无法存档、既読不记录」(2026-10-25 实测)。
    let save_root: std::path::PathBuf = match &opts.save_root {
        Some(dir) => dir.clone(),
        None => project.root().join("save"),
    };
    if let Some(fs) = &opts.save_fs {
        fs.create_dir_all(&save_root)
            .map_err(|e| Failure::runtime(format!("创建 save 根 {} 失败: {e}", save_root.display())))?;
    } else {
        yu_save::ensure_save_root_with(&save_root, &NativeSaveFs::default())
            .map_err(|e| Failure::runtime(format!("创建 save 根 {} 失败: {e}", save_root.display())))?;
    }
    let source = project.open_source()?;
    let aux = project.open_aux()?;
    crate::host_ui::report_boot_progress("mount", "挂载游戏数据…");
    // 脚本密钥:显式优先,否则按 exe 扫描 → 数据自举 → 默认值解析
    // (换钥作品不再停在 `fmt.ybn.key`)。解析结果留痕,便于排查"为什么行为不同"。
    let script_key = project.resolve_script_key(opts.script_key)?;
    log::info!(
        target: "yu-cli::engine",
        "script key: {} (source={})",
        script_key.hex(),
        script_key.source.describe()
    );
    // 翻译补丁识别只在这里发生一次:VM 执行层 codec 与显示层配置分开落地,
    // 启动路径不再按文本统计猜编码。
    let patch_profile = opts.patch.profile(project)?;
    log::info!(
        target: "yu-cli::engine",
        "patch: {} evidence={:?}",
        patch_profile.summary(),
        patch_profile.evidence
    );
    let mut display = patch_profile.display();
    // 运行时翻译:在 Vm::boot 之前装载,保证启动脚本的 GOSUB(角色注册)
    // 与第一句 WORD 都命中。表里的译文按显示 codec 编码;CP932 工程会
    // 扩展隧道表,扩展结果必须同时交给 VM 与渲染器。
    let translation = match &opts.translate {
        Some(path) => {
            let loaded = crate::translation::load(
                path,
                &patch_profile,
                source.as_ref(),
                Some(aux.as_ref()),
                script_key.bytes,
            )?;
            for warning in &loaded.report.warnings {
                log::warn!(target: "yu-cli::engine", "translate: {warning}");
            }
            log::info!(
                target: "yu-cli::engine",
                "translate: {} (source={})",
                loaded.report.summary(),
                path.display()
            );
            display = loaded.display;
            Some(loaded.table)
        }
        None => None,
    };
    // 补丁字体与编码路线正交(FONTCHANGER 同型):由宿主在渲染器初始化前
    // 强制注入;profile 只带路径与证据,不在这里读 9MiB 字体。
    let patch_font = patch_profile.font.clone();
    let uif = patch_profile.uif.clone();
    // 非 CP932 补丁(GBK/Big5/CP949/CP1252/UTF-8)的汉字不一定在原版
    // 日文字体里;UIF 走自己的强制字体,普通数据补丁(如 YURIS_TOOLS
    // ChangeFont)依赖运行时换字体。内核不执行 DLL,对“文本编码变了”的
    // 路线统一用逐字形缺字回退兜底;CP932/UIF 保持官方缺字行为。
    let font_fallback = patch_profile.execution != yu_format::Codec::Cp932;
    // `VARINFO[SJISCODE]` 的伪码是**构建指纹**,不是通用规则:官方原版
    // exe 返回真实字符码,字形页计算(`全角文字表示処理.txt`)依赖它;
    // 只有 exe 里确实出现补丁指令(`mov eax,0x824F`)才注入。
    let sjis_lead_remap = crate::sjis_remap::detect(project.root());
    if let Some((value, path)) = &sjis_lead_remap {
        log::info!(
            target: "yu-kernel",
            "[boot] SJISCODE 汉化补丁指纹: {value:#06x} ({})",
            path.display()
        );
    }
    // 宽松兼容模式同样放行第三方重打包的 `yscfg.ybn` 标题长度损伤
    // (长度字段=缓冲容量;官方 exe 实测能启动并显示标题)。
    let yscf_lenient = project.checksum_policy() == ChecksumPolicy::Loose;
    if yscf_lenient {
        log::info!(
            target: "yu-kernel",
            "[boot] yscfg 宽松解析:标题长度按文件剩余字节截断(compat=loose)"
        );
    }
    let boot = BootConfig {
        entry_label: opts.entry.clone(),
        fps: opts.fps,
        // `@_TIME` 本地时间基准(真实运行宿主注入;用例/trace 保持 None)。
        local_time: opts.local_time,
        record_events: opts.record_events,
        plan_ir: opts.plan_ir,
        debug_mode: opts.debug_mode,
        screen_color: opts.screen_color,
        dx_mode: opts.dx_mode,
        os_sound: opts.os_sound,
        media_readonly: opts.media_readonly,
        frame_ms: opts.frame_ms(),
        script_key: script_key.bytes,
        // 路径类系统变量由宿主注入(手册 `basic/svariable.html`)。
        // 缺失会让 `es_First.yst` 的 `$_SAVE_PATH` 走 Unimplemented(DIV-RT-010)。
        paths: host_paths(&save_root, &opts.path_overrides),
        // 同一组根的**真实**路径:`paths` 是它们的 CP932 投影(不可表示
        // 字符已是 `?`),文件系统查询(FILEINFO[EXIST]/[SIZE]/[FOLDER])
        // 必须以真实路径为准,否则含中文/韩文的根恒判不存在。
        save_root: Some(save_root.clone()),
        system_root: Some(crate::host_paths::resolve_system_root(
            &save_root,
            &opts.path_overrides,
        )),
        // `@_SAVE_PATH_TYPE`:游戏根 `yssfs.dat` 偏移 0x54(官方 0.495
        // `FUN_00460c80` 读 `<app>\yssfs.dat`,CRT fread 明文,只接受 0..=3)。
        // 文件缺失/全零 ⇒ 0,与官方等价。
        save_path_type: i64::from(read_save_path_type(project.root(), project.aux_root())),
        // v555 `PRODUCT[COM=34]`:存档盘剩余字节数(官方 GetDiskFreeSpaceExA)。
        // 只读查询;失败 ⇒ None,PRODUCT 写 0 并挂号。
        disk_free_bytes: yu_host_disk::free_bytes(&save_root),
        codecs: patch_profile.codecs(),
        display: display.clone(),
        translation,
        math3d_position_scale: resolve_math3d_scale(opts, project),
        sjis_lead_remap: sjis_lead_remap.map(|(value, _)| value),
        yscf_lenient,
        ..BootConfig::default()
    };
    crate::host_ui::report_boot_progress("tables", "装载脚本与表…");
    let mut vm = Vm::boot_with_aux(source, Some(aux), boot)
        .map_err(|d| Failure::runtime(format!("boot 失败: {d}")))?;
    let vm_boot_ms = boot_started.elapsed().as_secs_f64() * 1000.0;
    if let Some(platform) = &opts.platform {
        vm.set_host_fs(yu_rt::host_fs::HostFsHandle::new(PlatformHostFs(
            Arc::clone(&platform.0),
        )));
    }
    crate::host_ui::report_boot_progress("vm", "初始化虚拟机…");
    // 独立商业分支运行面:555 商业族(0.500/0.555)安装;旧版不安装,
    // 保持 c1549eb 行为。0.500 的 `ysc.ybn` 是 121 槽同族表,`TEXT` 等
    // 处理体已按反编译对拍确认与 v555 同形(`<v500-relirium>`)。
    if vm.semantics().is_v555_family() {
        vm.install_other_runtime();
    }
    // 游戏身份(窗口标题/图标/版本;宿主变量,不参与 VM 语义)。
    // 游戏名与 YU-RIS 版本都取自刚装载的表(数据自证),图标可选读 exe。
    let identity = crate::identity::Identity::from_boot(
        project,
        &vm.tables().boot.config.title,
        vm.tables().boot.yscm.version,
        opts.with_icon,
    );
    log::info!(target: "yu-cli::engine", "identity: {}", identity.summary());
    log::info!(
        target: "yu-cli::engine",
        "startup: vm boot (tables/entry/script)={:.1}ms",
        boot_started.elapsed().as_secs_f64() * 1000.0
    );
    let viewport = Viewport::new(
        vm.tables().boot.config.width,
        vm.tables().boot.config.height,
    );
    if viewport.width == 0 || viewport.height == 0 {
        return Err(Failure::runtime(format!(
            "工程 yscfg 视口非法: {}x{}",
            viewport.width, viewport.height
        )));
    }
    let probe_order = {
        // 扩展码表按构建换代:0.500 的 1/2 互换、5 换成 `.ydg`
        // (证据见 `yu_gfx::ImageFormat::from_code_v500`)。
        let from_config = if vm.tables().boot.yscm.version == 500 {
            probe_order_from_codes_v500(&vm.tables().boot.config.image_ext_order)
        } else {
            probe_order_from_codes(&vm.tables().boot.config.image_ext_order)
        };
        if from_config.is_empty() {
            yu_gfx::frame::default_probe_order()
        } else {
            from_config
        }
    };
    let mut gfx_config = GfxConfig::new(viewport)
        .with_display(display.clone())
        // `CGINFO[LINT/LINT2]` 回读:0.500 的 CGINFO 处理体与 v555 同形
        // (3552B、归一化反编译逐行一致),按钮脚本同一套 `es_button*.yst`。
        .with_button_number_info(vm.semantics().is_v555_family())
        // `WINDOWINFO[CAPTION=1]` 读的是引擎已创建窗口的标题;官方
        // `es_First.yst:133` 启动期把它写入 `$es.WindowCaption1`,
        // 存档 DNO=9 原样落盘。标题用 yscfg 的**原始字节**(CP932,
        // 与官方窗口标题/存档一致),不走显示 codec,避免 GBK/UTF-8
        // 补丁把日文标题转成 `?`。
        .with_window_caption(if vm.tables().boot.config.title.is_empty() {
            yu_format::Codec::Cp932.encode_lossy(identity.display_title(), b"window caption")
        } else {
            vm.tables().boot.config.title.clone()
        });
    // 0.255 的 62 字节 YSCF 短头没有扩展名优先序字段(布局已判定为
    // "无该字段");此时把宿主自己的探测序**显式注入**,而不是让内核
    // 在 GfxState 里静默兜底(A5)。V5/V292 仍只认工程 yscfg。
    if !vm.tables().boot.config.layout.has_image_ext_order() {
        gfx_config = gfx_config.with_image_probe_order(probe_order.clone());
    }
    gfx_config.cg_timing = opts.tuning.cg_timing;
    // VM 与帧报告必须看到同一个 `_DXMODE`(脚本分支和 display JSON 审计
    // 口径);以前只在 BootConfig 注入,帧上恒为 0。
    gfx_config = gfx_config.with_dx_mode(opts.dx_mode);
    crate::host_ui::report_boot_progress("render", "初始化渲染…");
    let mut gfx_state = GfxState::from_tables(vm.tables(), gfx_config)
        .map_err(|d| Failure::runtime(format!("GfxState 构造失败: {d}")))?;
    // 引擎全局纹理过滤真值:`FUN_00460924` 读完 `yscfg.dat` 后**无条件**写
    // `MAG=1`/`MIN=1`/`MIP=0`(LINEAR/LINEAR/POINT,无各向异性),不从设置
    // 文件读(docs/render-parity.md §4)。此前从未注入,后端一直用
    // `TextureFilter::unknown()`(POINT/POINT)占位 —— 立绘/背景位移时
    // 采样点吸附到 texel 网格,亚像素位移不产生视觉变化,于是观感是
    // 「一格格跳」而不是平滑移动。
    gfx_state.set_filter(yu_gfx::TextureFilter::engine_settings(
        yu_gfx::FilterMode::Linear,
        yu_gfx::FilterMode::Linear,
        yu_gfx::MipFilter::Point,
    ));
    let gfx_clear = gfx_state.config().clear;
    let state = Rc::new(RefCell::new(gfx_state));
    // 命令时刻表面会话:与 GfxState 共享同一 CPU 表面存储(直接写入 +
    // 同步资产解码 + 文本合成);呈现/查询/合成共用同一份像素。
    let surface_store = state.borrow().surface_store_handle();
    let surface_session = project.open_source().ok().map(|source| {
        Rc::new(RefCell::new(
            yu_render_core::surface_session::SurfaceSession::with_store(
                Rc::clone(&surface_store),
                source,
                CODEC,
                probe_order.clone(),
                opts.tuning,
                viewport,
                gfx_clear,
                freetype_rasterizer_factory(),
            ),
        ))
    });
    // `TEXT[ID]` 只解析**已存在**层(官方 `FUN_00414559`);VM 在 TEXT 命令
    // 时刻同步查 gfx,命中则拿到层表面宽高(引擎 `*(L+0x34)+0x78/+0x7c`)。
    {
        let gfx = Rc::clone(&state);
        vm.set_text_layer_probe(Some(Box::new(move |id: &[u8]| {
            // 命令执行期间宿主不应持有 gfx 借出;用 try_borrow 防御,
            // 冲突按“层不可解析”处理(官方错误路径),不 panic。
            gfx.try_borrow()
                .ok()
                .and_then(|g| g.text_layer_surface(id))
        })));
    }
    let mut gfx_host = GfxHost::new(state.clone());
    if let Some(session) = &surface_session {
        gfx_host.set_surface_session(Rc::clone(session));
    }
    // `CGINFO[ONMOUSE*]` 需要像素;统一走表面会话存储(资产/快照/影片),
    // 不再另开第三套 `TextureStore`。
    if let Some(session) = &surface_session {
        gfx_host.set_texture_sampler(Box::new(SessionSampler {
            session: Rc::clone(session),
        }));
    }
    // `SAVE[ID]/LOAD[ID]` 的图层像素通道:抓帧渲染器(独立 `TextureStore`,
    // 只在存/读档时用)+ 共享合成资产叠层。
    // 每帧写入(`COPY ID=:/W0/` 读的后缓冲)。
    let capture_bridge = {
        let capture = Rc::new(RefCell::new(crate::capture::GfxCapture::new(
            project.overlay().clone(),
        )));
        if let Some(session) = &surface_session {
            capture.borrow_mut().set_session(Rc::clone(session));
        }
        gfx_host.set_layer_capture(Box::new(crate::capture::SharedCapture(capture.clone())));
        Some(crate::capture::SharedCapture(capture))
    };
    vm.set_graphics_host(Box::new(gfx_host));
    // `MOVIE` 全屏影片:后端由 `movie_backend` + 宿主工厂选择。
    // 内置 = 内嵌 pl_mpeg(纯软件 MPEG-1);Android 外置 = MediaExtractor +
    // MediaCodec;`Auto` 外置失败回退内置。内核只做语义,解码/呈现全在
    // 端口之后(见 DIV-GFX-074)。
    vm.set_movie_host(crate::movie::build_movie_host(opts));
    let sound_state = if opts.os_sound {
        // 声音初始化跟随 `@_OS_SOUND` 开关：关时不装宿主（与既有行为一致）。
        let loader = VfsSoundLoader {
            source: project.open_source()?,
        };
        // 官方 0.495 架构(REA `0x422ab0` → `0x422c65`):装载只读头部
        // (`ov_time_total`)并建 0.5s 环,音频按需解码;本内核同构
        // (`yu_sound::stream`),不在 tick 里整段解码。
        let sound_state = Arc::new(Mutex::new({
            let mut sound = SoundState::new(Box::new(loader));
            // 0.500/0.555 商业族的声音扩展名表含 `.opus`(官方 exe
            // `0x1d95e0`);旧版只有 `.ogg/.wav`。按语义档门控,不按游戏名。
            sound.set_probe_opus(vm.semantics().is_v555_family());
            sound
        }));
        let yscm = vm.tables().boot.yscm.clone();
        vm.set_sound_host(Box::new(SoundHost::new(sound_state.clone(), yscm)));
        Some(sound_state)
    } else {
        None
    };
    // 存档域宿主:同一 `SaveHost` 全部命令时刻同步——
    // ① 安装进 VM(同步契约:SAVE 预约/刷盘、LOAD 拉取,REA 0x44d73d/
    //    0x447b3d 的命令时刻时序);
    // ② 事件事实(FILEACT/SAVEINFO/FILEINFO)也由 `Vm::emit` 命令时刻同步
    //    喂入(与 Graphics/Sound 同口径;帧末 drain 不得重复消费)。
    // 可写 = 默认(2026-10-24 主人令;原版存档已备份 save-backup-20261024/)。
    let save_host = {
        // 可写 = 默认(2026-10-24 主人令;原版存档已备份 save-backup-20261024/)。
        let save_state = Arc::new(Mutex::new(match &opts.save_fs {
            Some(fs) => SaveState::with_fs(save_root.clone(), true, fs.clone()),
            None => SaveState::new(save_root.clone(), true),
        }));
        // 存档块压缩层按**引擎代号**选:随包带 `YSSnp.dll` 的构建(0.481 商业包)
        // 写 Google Snappy,否则写 zlib level 1(0.495 SDK 语料形态)。
        // 依据:该 DLL 导出 `YSSnp_Compress`/`YSSnp_Uncompress`,实机存档块
        // 逐块解出即 Snappy;0.495 SDK 存档块首为 `78 01`(zlib level 1)。
        if let Ok(mut state) = save_state.lock() {
            // 宿主显式指定的层优先于引擎代号信号(`--save-codec`)。
            let codec = opts
                .save_codec
                .unwrap_or_else(|| detect_block_codec(project.root()));
            state.set_block_codec(codec);
            // 5xx 商业族(500..=555)与 0.495 共用容器 0x1E0,但缩略图描述符是
            // A=1680/+0x88;由语义层按族门控,不在这里比较版本号。
            if vm.semantics().save_image == yu_rt::semantics::SaveImageMode::V555 {
                state.set_image_layout_override(Some(yu_save::image_block::LAYOUT_V555));
            }
            // 带 MEM 的商业表(0.481/0.494/0.500/0.555)在同一写盘窗口
            // 重复预约 DNO 时直接错误返回(0.481 `0x44dc19` / 0.555
            // `0x44b874:155`);DNO=1024 不是保留号。
            state.set_duplicate_dno_error(vm.semantics().save_mem_pack);
            // 容器版本 = **官方 exe 的 LOAD 校验常量**,不是 yscfg/引擎版本:
            // 0.495→0x1E0、0.479→0x138、0.466→0x0C0、0.481→0x1E1(REA
            // 2026-11-15)。写错会导致官方弹 yse 108040「セーブデータの
            // バージョンが異なります」——我们的存档官方读不了。
            // 探测不到 exe 时留空,由盘上 `.sd` / 压缩层默认值兜底。
            if let Some(version) = detect_save_container_version(project.root()) {
                state.set_container_version(version);
                // `TASKINFO[SCRIPTPOS]` 线格式与容器版本同源(0.450–0.479(0.13)
                // = u16 GOSUB 计数,0.480+ = u8):必须与写盘档案一起注入 VM,
                // 否则写出的任务块官方读档时脚本名错位(「417」)。
                let wire = yu_save::profile::profile_for(version)
                    .map(|p| p.scriptpos)
                    .unwrap_or(yu_rt::scriptpos::WIRE_GOSUB_U8);
                vm.set_scriptpos_wire(wire);
            }
        }
        let yscm = vm.tables().boot.yscm.clone();
        let host = SaveHost::new(save_state, yscm);
        // 开机先扫一遍槽表(盘上事实;LOAD 读侧的地基)。
        host.state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .refresh_slots();
        vm.set_save_host(Box::new(host.clone()));
        Some(host)
    };
    log::info!(
        target: "yu-cli::engine",
        "startup: boot rest (gfx/sound/save)={:.1}ms",
        boot_started.elapsed().as_secs_f64() * 1000.0
    );
    let boot_rest_ms = (boot_started.elapsed().as_secs_f64() * 1000.0 - vm_boot_ms).max(0.0);
    Ok(BootBundle {
        vm,
        state,
        sound: sound_state,
        save_host,
        viewport,
        probe_order,
        capture_bridge,
        identity,
        display,
        patch_font,
        uif,
        font_fallback,
        surface_session,
        vm_boot_ms,
        boot_rest_ms,
    })
}



fn push_history(history: &mut VecDeque<f64>, value: f64) {
    if history.len() == 120 {
        history.pop_front();
    }
    history.push_back(value);
}

fn average(history: &VecDeque<f64>) -> f64 {
    if history.is_empty() {
        return 0.0;
    }
    history.iter().sum::<f64>() / history.len() as f64
}

/// 按宿主给定的引擎参数拼 wgpu `DeviceOptions`。
///
/// 取值表只有 `yu_backend_wgpu::GpuBackend` 一份(Android 宿主的
/// `gpu_backend` 配置键走同一份);CLI 的 `--wgpu-backend/--wgpu-adapter`
/// 与 Android JSON 都落到 [`EngineOptions::gpu_backend`]/[`EngineOptions::gpu_adapter`],
/// 这里不再读环境变量。
#[cfg(feature = "backend-wgpu")]
fn device_options(opts: &EngineOptions) -> DeviceOptions {
    DeviceOptions {
        backends: opts.gpu_backend.backends(),
        adapter_name: opts
            .gpu_adapter
            .as_ref()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty()),
        ..DeviceOptions::default()
    }
}

/// 把 `PlatformSvc` 端口桥接为 `yu-rt::host_fs::HostFs`(`FILEINFO` 查询)。
struct PlatformHostFs(Arc<dyn crate::ports::PlatformSvc>);

impl yu_rt::host_fs::HostFs for PlatformHostFs {
    fn size(&self, path: &std::path::Path) -> Option<u64> {
        self.0.file_size(path)
    }
    fn exists(&self, path: &std::path::Path) -> bool {
        self.0.path_exists(path)
    }
    fn is_dir(&self, path: &std::path::Path) -> bool {
        self.0.is_dir(path)
    }
    fn find_executable(&self, path: &std::path::Path) -> Option<Vec<u8>> {
        self.0.find_executable(path)
    }
}

/// 宿主注入的路径系统变量(手册 `basic/svariable.html`)。
///
/// 平台默认解析与宿主覆盖合成见 [`crate::host_paths`]:桌面读环境变量,
/// Android 等无环境变量的平台由宿主显式给目录。
fn host_paths(save_root: &std::path::Path, overrides: &HostPathOverrides) -> yu_rt::vm::HostPaths {
    crate::host_paths::resolve_host_paths(save_root, overrides, &HostPlatformHome::resolve())
}

/// 读游戏根的 `yssfs.dat`(「セーブファイル設定.exe」写出的存档路径设置)。
///
/// 官方 0.495 `FUN_00460c80` 读 `<app>\yssfs.dat`,取偏移 0x54 的 u32 写
/// `[0x801324]`(只接受 0..=3)。文件缺失、过短或值超域都等价于 0。
/// 先找工程根,再找辅助根(SDK 形态下 exe 与数据不同目录)。
fn read_save_path_type(root: &std::path::Path, aux: &std::path::Path) -> u32 {
    for dir in [root, aux] {
        if let Ok(bytes) = std::fs::read(dir.join("yssfs.dat")) {
            return yu_format::yssfs::save_path_type(&bytes);
        }
    }
    0
}

/// 存档块压缩层:引擎根有 `YSSnp.dll` ⇒ Snappy,否则 zlib level 1。
///
/// `YSSnp.dll` 是引擎自带的压缩层实现(导出 `YSSnp_Compress` /
/// `YSSnp_Uncompress` / `YSSnp_CompressedLength` / `YSSnp_UncompressedLength`),
/// 所以它的存在就是「这一代写 Snappy」的直接信号。
fn detect_block_codec(root: &std::path::Path) -> yu_format::yssd::BlockCodec {
    if root.join("YSSnp.dll").is_file() {
        yu_format::yssd::BlockCodec::Snappy
    } else {
        yu_format::yssd::BlockCodec::Zlib
    }
}

/// 官方引擎的写盘容器版本(LOAD 校验常量)探测。
///
/// 官方 LOAD 在读完 `YSSD` 魔数后立刻 `CMP reg, imm32` 精确校验容器版本,
/// 不等即弹 yse 108040「セーブデータのバージョンが異なります」。这个立即数
/// 就是该构建**写盘必须使用**的容器版本,与 yscfg/引擎版本无关
/// (REA 2026-11-15:0.495 = `0x1E0`、0.479 = `0x138`、0.466 = `0x0C0`、
/// 0.481 商业包 = `0x1E1`)。
///
/// 扫描工程根 `*.exe`(按体积降序,游戏本体通常远大于安装器/设置器):
/// 定位 `81 FA 'YSSD'`(`CMP EDX, 0x44535359`),取紧随其后的版本比较
/// 立即数。单个 exe 内候选冲突 ⇒ 跳过该 exe;全部无候选 ⇒ `None`(不猜,
/// 由盘上 `.sd` 或压缩层默认值兜底)。
///
/// 安装器/设置器/宿主自身的 exe 不参与:实测 `inst.exe` 也带 YSSD 校验,
/// 但常量是旧代的 `0x0C0`;若它比游戏本体大或被先扫到,会把存档写坏。
fn detect_save_container_version(root: &std::path::Path) -> Option<u32> {
    const MAGIC_CMP: [u8; 6] = [0x81, 0xFA, b'Y', b'S', b'S', b'D'];
    const WINDOW: usize = 96;
    const MAX_EXE_BYTES: u64 = 64 * 1024 * 1024;
    let mut exes: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("exe"))
                && !crate::patch::is_helper_exe(path)
        })
        .filter_map(|path| {
            let len = path.metadata().ok()?.len();
            (len > 0 && len <= MAX_EXE_BYTES).then_some((len, path))
        })
        .collect();
    exes.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path) in exes {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mut candidates = Vec::new();
        let mut at = 0usize;
        while let Some(found) = find_subslice(&bytes[at..], &MAGIC_CMP) {
            let start = at + found + MAGIC_CMP.len();
            let end = (start + WINDOW).min(bytes.len());
            if let Some(version) = first_version_cmp(&bytes[start..end]) {
                candidates.push(version);
            }
            at = start;
        }
        if candidates.is_empty() {
            continue;
        }
        let first = candidates[0];
        if candidates.iter().all(|&version| version == first) {
            log::debug!(
                target: "yu-engine::save",
                "save container version {first:#x} from {}",
                path.display()
            );
            return Some(first);
        }
    }
    None
}

/// 在窗口内找第一条「寄存器/EAX 与 16 位以内立即数比较」的指令立即数。
fn first_version_cmp(window: &[u8]) -> Option<u32> {
    let read = |at: usize| {
        u32::from_le_bytes([window[at], window[at + 1], window[at + 2], window[at + 3]])
    };
    let mut at = 0usize;
    while at < window.len() {
        let imm = match window[at] {
            // CMP r32, imm32(81 /7;常见 EDX/ECX/ESI/EDI/EBX)。
            0x81 if at + 6 <= window.len()
                && matches!(window[at + 1], 0xFA | 0xF9 | 0xFE | 0xFF | 0xFB | 0xFD) =>
            {
                Some(read(at + 2))
            }
            // CMP EAX, imm32。
            0x3D if at + 5 <= window.len() => Some(read(at + 1)),
            _ => None,
        };
        // 容器版本是小的格式修订号(实测 0x0C0/0x138/0x1E0/0x1E1)。
        if let Some(version) = imm.filter(|version| (0x10..=0xFFFF).contains(version)) {
            return Some(version);
        }
        at += 1;
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod save_version_probe_tests {
    use super::{detect_save_container_version, first_version_cmp};

    /// 官方 exe 的版本比较形态(0.495 实测字节):`81 FA 59 53 53 44`
    /// (CMP EDX,'YSSD')后 29 字节处的 `81 FA E0 01 00 00`。
    #[test]
    fn version_cmp_reads_register_immediate() {
        assert_eq!(
            first_version_cmp(&[0x81, 0xFA, 0xE0, 0x01, 0x00, 0x00]),
            Some(0x1E0)
        );
        assert_eq!(
            first_version_cmp(&[0x81, 0xF9, 0x38, 0x01, 0x00, 0x00]),
            Some(0x138)
        );
        // CMP EAX, imm32。
        assert_eq!(first_version_cmp(&[0x3D, 0xC0, 0x00, 0x00, 0x00]), Some(0x0C0));
        // 0 / 魔数自身不算版本。
        assert_eq!(first_version_cmp(&[0x81, 0xFA, 0x00, 0x00, 0x00, 0x00]), None);
        assert_eq!(
            first_version_cmp(&[0x81, 0xFA, 0x59, 0x53, 0x53, 0x44]),
            None
        );
    }

    #[test]
    fn detect_skips_exe_without_pattern() {
        let root = super::tests_support_temp_root("sv-probe-empty");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("dummy.exe"), b"not a pe").unwrap();
        assert_eq!(detect_save_container_version(&root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 合成一个含官方 LOAD 指令形态的最小 exe:`81 FA 'YSSD'` + `81 FA imm32`。
    fn synthetic_exe(version: u32, len: usize) -> Vec<u8> {
        let mut bytes = vec![0x90u8; len.max(64)];
        bytes[8..14].copy_from_slice(&[0x81, 0xFA, b'Y', b'S', b'S', b'D']);
        bytes[14] = 0x81;
        bytes[15] = 0xFA;
        bytes[16..20].copy_from_slice(&version.to_le_bytes());
        bytes
    }

    /// 安装器 `inst.exe` 也带 YSSD 校验(实测旧代 `0x0C0`),且可能比游戏本体
    /// 大;必须跳过,否则会把存档写成旧代版本。
    #[test]
    fn detect_skips_installer_exe() {
        let root = super::tests_support_temp_root("sv-probe-installer");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("inst.exe"), synthetic_exe(0x0C0, 4096)).unwrap();
        std::fs::write(root.join("game.exe"), synthetic_exe(0x138, 2048)).unwrap();
        assert_eq!(detect_save_container_version(&root), Some(0x138));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 官方 0.495 SDK exe 的真实常量(真值层级 2;缺样本环境显式跳过)。
    ///
    /// `YURIS_SAMPLE_SDK0495` 有两种既有约定(指向包根或 `システム/`),
    /// 两种都接受。CI 的免样本门禁会跑 `yu-engine --lib`;缺样本时必须显式
    /// 跳过,不能 panic(否则整个 ci job 变红)。
    #[test]
    fn detect_reads_official_0495_constant() {
        let Some(sdk) = std::env::var_os("YURIS_SAMPLE_SDK0495") else {
            eprintln!("skip: YURIS_SAMPLE_SDK0495 未设置(无官方 SDK 样本,显式跳过)");
            return;
        };
        let sdk = std::path::PathBuf::from(&sdk);
        let dir = [sdk.clone(), sdk.join("システム")]
            .into_iter()
            .find(|dir| dir.join("yu-ris.exe").is_file())
            .unwrap_or_else(|| panic!("官方 yu-ris.exe 不可读: {}", sdk.display()));
        assert_eq!(detect_save_container_version(&dir), Some(0x1E0));
    }
}

#[cfg(test)]
fn tests_support_temp_root(tag: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp")
        .join(tag)
}

#[cfg(test)]
mod realtime_clock_tests {
    use super::RealtimeClock;
    use std::time::{Duration, Instant};

    #[test]
    fn long_gap_advances_full_wall_time() {
        let t0 = Instant::now();
        let mut clock = RealtimeClock::new(t0);
        let (now_ms, delta_ms, dropped_ms) = clock.advance(t0 + Duration::from_millis(700));
        assert_eq!((now_ms, delta_ms, dropped_ms), (700, 700, 0));
        assert_eq!(clock.dropped_total_ms, 0);
    }

    #[test]
    fn explicit_cap_is_counted_not_silent() {
        let t0 = Instant::now();
        let mut clock = RealtimeClock::new(t0);
        clock.cap_ms = Some(500);
        let (now_ms, delta_ms, dropped_ms) = clock.advance(t0 + Duration::from_millis(700));
        assert_eq!((now_ms, delta_ms, dropped_ms), (500, 500, 200));
        assert_eq!(clock.dropped_total_ms, 200);
        assert_eq!(clock.dropped_frames, 1);
    }

    #[test]
    fn clearing_cap_restores_lossless_clock() {
        let t0 = Instant::now();
        let mut clock = RealtimeClock::new(t0);
        clock.cap_ms = Some(500);
        clock.advance(t0 + Duration::from_millis(700));
        clock.cap_ms = None;
        let (now_ms, delta_ms, dropped_ms) = clock.advance(t0 + Duration::from_millis(1400));
        assert_eq!((now_ms, delta_ms, dropped_ms), (1200, 700, 0));
        assert_eq!(clock.dropped_total_ms, 200, "清掉上限后不再新增丢弃");
    }

    #[test]
    fn pause_reset_discards_without_rewinding() {
        let t0 = Instant::now();
        let mut clock = RealtimeClock::new(t0);
        let (before, ..) = clock.advance(t0 + Duration::from_millis(100));
        assert_eq!(before, 100);
        // 暂停 5s;恢复时 reset 丢弃暂停时长,但时钟不回退。
        clock.reset(t0 + Duration::from_secs(5));
        let (after, delta_ms, _) =
            clock.advance(t0 + Duration::from_secs(5) + Duration::from_millis(16));
        assert_eq!(after, 116);
        assert_eq!(delta_ms, 16);
    }

    #[test]
    fn sixty_hz_microseconds_average_to_one_second() {
        let t0 = Instant::now();
        let mut clock = RealtimeClock::new(t0);
        let mut sum = 0u32;
        for i in 1..=60u32 {
            let (_, delta_ms, _) = clock.advance(t0 + Duration::from_micros(16_667 * u64::from(i)));
            sum += delta_ms;
        }
        assert_eq!(clock.last_ms, 1000, "60×16.667ms 应取整到 1000ms");
        assert_eq!(sum, 1000, "逐帧增量之和必须等于总推进,不能丢毫秒");
    }
}

#[cfg(test)]
mod patch_font_engine_tests {
    use super::*;

    /// 真实字体补丁样本(环境变量指向补丁根:含 `hook.ini` + ttf)。
    /// 缺样本时显式跳过(与官方 SDK 样本测试同口径,禁止空跑冒充通过)。
    #[test]
    fn real_patch_font_is_detected_and_forced() {
        let Some(root) = std::env::var_os("YURIS_SAMPLE_FONT_PATCH") else {
            eprintln!("skip: YURIS_SAMPLE_FONT_PATCH 未设置(无字体补丁样本,显式跳过)");
            return;
        };
        let font = crate::patch::detect_patch_font_in(std::path::Path::new(&root))
            .unwrap()
            .expect("应检测到补丁字体");
        let actual = yu_font::families_from_bytes(&font.load().unwrap())
            .into_iter()
            .next()
            .expect("字体应有 family");

        // 默认(宿主未选字体):注入 + 强制全部 FONT 请求。
        let mut opts = EngineOptions::default();
        apply_patch_font(&mut opts, &font).unwrap();
        assert!(opts.font_lock, "补丁字体必须强制,否则脚本点名的文本错形");
        assert_eq!(opts.font_bytes.len(), 1);
        assert!(matches!(opts.font, FontChoice::HostFont(0)));

        // 宿主按名字选了同一 family:提升为强制,并保证字体字节可用。
        let mut opts = EngineOptions {
            font: FontChoice::Family(actual.clone()),
            ..EngineOptions::default()
        };
        apply_patch_font(&mut opts, &font).unwrap();
        assert!(opts.font_lock, "同 family 的宿主选择也要提升为强制");
        assert_eq!(opts.font_bytes.len(), 1, "只有名字没有字节时必须补注入");

        // 宿主选了别的 family 但没有锁:补丁字体接管(载体字只有它能解码)。
        let mut opts = EngineOptions {
            font: FontChoice::Family("MS Gothic".to_string()),
            ..EngineOptions::default()
        };
        apply_patch_font(&mut opts, &font).unwrap();
        assert!(opts.font_lock, "未锁的宿主字体不足以解码载体字");
        assert_eq!(opts.font_bytes.len(), 1);

        // 宿主显式 `--font-lock` 指定别的字体:尊重宿主。
        let mut opts = EngineOptions {
            font: FontChoice::Family("MS Gothic".to_string()),
            font_lock: true,
            ..EngineOptions::default()
        };
        apply_patch_font(&mut opts, &font).unwrap();
        assert!(opts.font_lock);
        assert!(opts.font_bytes.is_empty(), "显式锁定的宿主字体优先");
    }

    #[test]
    fn compat_mode_parse_and_policy_mapping() {
        assert_eq!(CompatMode::default(), CompatMode::Auto);
        assert!(CompatMode::parse("AUDO").is_err());
        for value in ["auto", " Auto ", "strict", "LOOSE"] {
            assert!(CompatMode::parse(value).is_ok(), "{value}");
        }
        assert!(CompatMode::parse("relaxed").is_err());
        assert_eq!(CompatMode::parse("strict").unwrap(), CompatMode::Strict);
        assert_eq!(CompatMode::parse("loose").unwrap(), CompatMode::Loose);
        // `Auto` 首轮严格,失败后才宽松;`Strict` 保留旧行为。
        assert_eq!(CompatMode::Auto.checksum_policy(), ChecksumPolicy::Strict);
        assert_eq!(CompatMode::Loose.checksum_policy(), ChecksumPolicy::Loose);
        assert_eq!(
            CompatMode::Strict.checksum_policy(),
            ChecksumPolicy::Strict
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod emote_frame_tests {
    use super::*;
    use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
    use yu_gfx::{Clear, ParamTable};
    use yu_rt::event::{ArgValue, Domain, VmEvent};
    use yu_rt::tables::YscmTable;
    use yu_rt::value::Value;
    use yu_vfs::{Codec as VfsCodec, MemSource, Mount};

    fn sample() -> Option<(Vec<u8>, u32)> {
        let path = std::env::var_os("YURIS_EMOTE_SAMPLE")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("YURIS_SAMPLE_SDK0495").map(|sdk| {
                    std::path::Path::new(&sdk).join("data/cg/stand/emote_test.psb")
                })
            })
            .or_else(|| {
                std::env::var_os("YURIS_SAMPLE_ERIS_ROOT").map(|root| {
                    std::path::Path::new(&root).join("data/cg/stand/emote_test.psb")
                })
            })?;
        if !path.exists() {
            return None;
        }
        let raw = std::env::var("YURIS_EMOTE_KEY").ok()?;
        let trimmed = raw.trim();
        let key = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            trimmed.parse::<u32>().ok()?
        };
        Some((std::fs::read(path).ok()?, key))
    }

    fn frame(asset: &[u8]) -> CompositorFrame {
        let fmt = CommandTable {
            version: 495,
            commands: vec![FmtCommand {
                name: "CG".into(),
                argc: 9,
                args: ["ID", "FILE", "E", "A", "X", "Y", "Z", "SX", "SY"]
                    .iter()
                    .map(|name| FmtArg {
                        name: (*name).into(),
                        flag: if matches!(*name, "ID" | "FILE") { 1 } else { 0 },
                        kind: 0,
                    })
                    .collect(),
            }],
            messages: Vec::new(),
            key_table: Box::new([0u8; 256]),
        };
        let table = ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"));
        let slot = |name: &str| {
            table
                .params("CG")
                .expect("CG")
                .iter()
                .position(|param| param.name == name)
                .map(|index| u8::try_from(index).expect("slot"))
                .expect("param")
        };
        let arg = |name: &str, value: Value| ArgValue::new(slot(name), value);
        let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
        gfx.consume_events(&[
            VmEvent::FrameStart { frame: 1 },
            VmEvent::DomainCall {
                frame: 1,
                domain: Domain::Graphics,
                name: "CG".to_string(),
                args: vec![
                    arg("ID", Value::Str(b"SPLBUF1".to_vec())),
                    arg("FILE", Value::Str(asset.to_vec())),
                    arg("E", Value::Int(1)),
                    arg("A", Value::Int(256)),
                    arg("X", Value::Int(2)),
                    arg("Y", Value::Int(2)),
                    arg("Z", Value::Int(0)),
                    arg("SX", Value::Int(8)),
                    arg("SY", Value::Int(8)),
                ],
                script: None,
                pc: None,
            },
            VmEvent::FrameEnd { frame: 1 },
        ]);
        let mut frame = gfx.frame();
        frame.clear = Clear::explicit([255, 255, 255, 255]);
        for layer in &mut frame.layers {
            if layer.id.as_bytes() == b":/W0/SPLBUF1" {
                std::sync::Arc::make_mut(layer).emote = true;
            }
        }
        for pass in &mut frame.passes {
            for op in &mut pass.ops {
                if let Op::Layer(layer) = op {
                    if layer.id.as_bytes() == b":/W0/SPLBUF1" {
                        std::sync::Arc::make_mut(layer).emote = true;
                    }
                }
            }
        }
        frame
    }

    #[test]
    fn engine_registers_emote_canvas_by_layer_and_asset() {
        let Some((bytes, key)) = sample() else {
            eprintln!("skip: 缺 emote_test.psb / YURIS_EMOTE_KEY,显式跳过");
            return;
        };
        let mut source = MemSource::new(VfsCodec::Cp932);
        source
            .insert(b"cg/stand/emote_test.psb", bytes)
            .expect("insert psb");
        let mut mount = Mount::new(VfsCodec::Cp932);
        mount.push(Box::new(source));
        let mut host = yu_emote_host::EmoteHost::new_cpu(yu_emote_host::EmoteConfig {
            screen: [8, 8],
            key: Some(key),
            probe_order: vec![ImageFormat::Psb],
            codec: yu_format::Codec::Cp932,
            dx_mode: 0,
        })
        .expect("E-mote host");
        let layer = yu_gfx::LayerId::new(b":/W0/SPLBUF1".to_vec());
        let canvas = host
            .probe_layer(&layer, 1, b"cg/stand/emote_test", None, &mount)
            .expect("psb recognized");
        if !host.is_available() {
            eprintln!("skip: E-mote 设备不可用,显式跳过");
            return;
        }
        assert!(canvas.width > 0 && canvas.height > 0);

        let frame = frame(b"cg/stand/emote_test");
        let maps = Engine::emote_external_maps(&mut host, &frame, 0);
        #[cfg(feature = "backend-wgpu")]
        assert!(maps.gpu.is_empty(), "CPU 宿主不应产出 GPU 外部画面");
        let _ = (&layer, &TextureRef::Asset(b"cg/stand/emote_test".to_vec()));
        assert!(host.capability(), "首帧渲染成功后能力位应为 true");
    }
}
