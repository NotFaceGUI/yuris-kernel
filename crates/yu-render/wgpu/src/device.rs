//! wgpu instance/adapter/device 初始化。
//!
//! 本模块只做三件事:
//! 1. 按 [`DeviceOptions`] 选后端与适配器(可指定名称子串,供环境变量覆盖);
//! 2. 请求 device/queue;不开任何 experimental feature;
//! 3. 把适配器信息固化成可写进报告的快照。
//!
//! 目标格式固定 [`wgpu::TextureFormat::Rgba8Unorm`]:引擎在 gamma 编码的
//! 8-bit 存储值上混合(D3D9 默认,未设 `D3DRS_SRGBWRITEENABLE`),所以这里
//! **禁止**任何 sRGB 格式与隐式线性化。见 `docs/render-parity.md` §10/§12。

use yu_log::{Boundary, Diag};

/// 本 crate 新增的 `platform.gpu.*` 诊断码。
///
/// `yu-log` 当前只登记 `vfs.*`/`log.*`;GPU 码域按任务书要求在本 crate 内
/// 声明,不静默改 `yu-log`。README 的“错误码清单”逐条列出理由。
pub mod code {
    /// 没有满足条件的适配器(含名称过滤无匹配)。
    pub const ADAPTER_UNAVAILABLE: &str = "platform.gpu.adapter_unavailable";
    /// 适配器存在但 device 请求失败。
    pub const DEVICE: &str = "platform.gpu.device";
    /// 目标尺寸超过设备 `max_texture_dimension_2d`。
    pub const LIMIT: &str = "platform.gpu.limit";
    /// 目标纹理/管线创建被 wgpu 验证拒绝。
    pub const TARGET: &str = "platform.gpu.target";
    /// 读回缓冲映射失败。
    pub const READBACK: &str = "platform.gpu.readback";
}

/// 选卡与建设备参数。
#[derive(Clone, Debug)]
pub struct DeviceOptions {
    /// 启用的后端;`None` = wgpu 默认(`PRIMARY`,Windows 上 DX12/Vulkan)。
    pub backends: Option<wgpu::Backends>,
    /// 电源偏好(默认高性能独显)。
    pub power_preference: wgpu::PowerPreference,
    /// 适配器名称子串(ASCII 大小写不敏感);`None` = 交给 wgpu 选。
    pub adapter_name: Option<String>,
    /// 强制软件适配器(测试/无独显环境用)。
    pub force_fallback_adapter: bool,
    /// 请求的 limits;默认 [`wgpu::Limits::default`]。
    pub limits: wgpu::Limits,
    /// 平台 display 连接(仅 **GLES 必需**)。
    ///
    /// `InstanceDescriptor::display` 为 `None` 时,wgpu 拒绝用
    /// `create_surface()` 建窗口 surface,错误是
    /// 「No `DisplayHandle` is available」——Android 的 GLES 后端正是这种情况,
    /// 所以宿主在要上屏时必须提供。
    pub display: Option<AndroidNdkDisplay>,
}

impl Default for DeviceOptions {
    fn default() -> Self {
        Self {
            backends: None,
            power_preference: wgpu::PowerPreference::HighPerformance,
            adapter_name: None,
            force_fallback_adapter: false,
            limits: wgpu::Limits::default(),
            display: None,
        }
    }
}

/// 写进渲染报告的适配器快照(稳定字符串,不含指针/时间)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterSummary {
    pub name: String,
    pub backend: String,
    pub device_type: String,
    pub driver: String,
    pub driver_info: String,
    pub vendor: u32,
    pub device: u32,
}

impl AdapterSummary {
    fn from_info(info: &wgpu::AdapterInfo) -> Self {
        Self {
            name: info.name.clone(),
            backend: backend_name(info.backend).to_string(),
            device_type: device_type_name(info.device_type).to_string(),
            driver: info.driver.clone(),
            driver_info: info.driver_info.clone(),
            vendor: info.vendor,
            device: info.device,
        }
    }
}

/// GPU 底层接口选择(宿主/CLI/环境变量共用的**唯一**取值表)。
///
/// 以前这份词表存在三处,取值集合还不一致:
///
/// | 入口 | 旧取值 |
/// |---|---|
/// | CLI `--wgpu-backend`(旧 `YURIS_WGPU_BACKEND`) | `dx12\|vulkan\|gl\|primary\|all` |
/// | Android `run-config.json` `gpu_backend` | `auto\|gles\|vulkan` |
///
/// 现在统一在这里:`auto` = 平台最优顺序(见 [`Self::ladder`]),
/// `gles`/`gl` 同义,`dx12`/`metal` 等按名字直接映射到 `wgpu::Backends`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuBackend {
    /// 平台最优顺序:桌面按 wgpu 默认(`PRIMARY`),Android **先 GLES 再
    /// Vulkan**。移动 Vulkan 驱动是崩溃率最高的组件(华为 Maleoon 实测
    /// 选 Vulkan 直接闪退,模拟器 gfxstream 在 `vkQueueSubmit` 崩溃);
    /// 本引擎是纯 2D 图元 + 纹理合成,GLES 足够。GLES 的 `read_write`
    /// storage image 翻译不完整只会让 GPU 文本 pass 停用、文本回退 CPU
    /// 合成(见 `text_gpu::probe`),不影响正确性。
    #[default]
    Auto,
    /// wgpu 默认后端集(`PRIMARY`:Windows DX12+Vulkan,macOS Metal)。
    Primary,
    Dx12,
    Vulkan,
    /// GL / GLES(同一 `wgpu::Backends::GL` 位)。
    Gl,
    /// 全部已编译后端(探针/取证用)。
    All,
}

impl GpuBackend {
    /// 用户取值 → 接口(大小写不敏感、允许首尾空白)。
    ///
    /// 取值集合 = 两个旧入口的**并集**,不新增别名:
    /// CLI `--wgpu-backend`(旧 `YURIS_WGPU_BACKEND`)的 `dx12|d3d12|vulkan|gl|gles|primary|all`
    /// 与 Android 配置的 `auto|gles|gl|vulkan`。
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "primary" => Ok(Self::Primary),
            "dx12" | "d3d12" => Ok(Self::Dx12),
            "vulkan" => Ok(Self::Vulkan),
            "gl" | "gles" => Ok(Self::Gl),
            "all" => Ok(Self::All),
            other => Err(format!(
                "gpu_backend 只接受 auto|primary|dx12|vulkan|gl|gles|all,收到 `{other}`"
            )),
        }
    }

    /// 规范名(诊断/配置回写用;`gl` 恒写 `gl`)。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Primary => "primary",
            Self::Dx12 => "dx12",
            Self::Vulkan => "vulkan",
            Self::Gl => "gl",
            Self::All => "all",
        }
    }

    /// 直接映射到 `wgpu::Backends`;`Auto` 返回 `None`(交调用方按平台定顺序)。
    pub const fn backends(self) -> Option<wgpu::Backends> {
        match self {
            Self::Auto => None,
            Self::Primary => Some(wgpu::Backends::PRIMARY),
            Self::Dx12 => Some(wgpu::Backends::DX12),
            Self::Vulkan => Some(wgpu::Backends::VULKAN),
            Self::Gl => Some(wgpu::Backends::GL),
            Self::All => Some(wgpu::Backends::all()),
        }
    }

    /// 回退链 `(名字, Backends)`。
    ///
    /// `Some` 项 = 只试这一个(显式选择不许静默换后端);`Auto` = 按平台
    /// 给顺序:
    /// - `cfg(target_os = "android")`:GLES → Vulkan(移动 Vulkan 驱动
    ///   崩溃率高,见 [`Self::Auto`] 注释);
    /// - 其余:`PRIMARY` 单步(wgpu 自己排序)。
    pub fn ladder(self) -> Vec<(&'static str, wgpu::Backends)> {
        if let Some(backends) = self.backends() {
            return vec![(self.as_str(), backends)];
        }
        #[cfg(target_os = "android")]
        {
            Self::android_auto_ladder()
        }
        #[cfg(not(target_os = "android"))]
        {
            vec![("primary", wgpu::Backends::PRIMARY)]
        }
    }

    /// Android `auto` 的固定顺序:GLES 优先,Vulkan 兜底。
    ///
    /// 反转理由(2026-12-13):原先是 Vulkan 优先,只为绕开 GLES 文本
    /// pass 的 naga→GLSL 缺陷;现在 GPU 文本在建管线后会跑一次像素探针,
    /// 不可用就回退 CPU 合成(`text_gpu::probe`),文本不再依赖 Vulkan。
    /// 而 Vulkan 在移动端恰恰是最容易崩的:华为 Maleoon(Mate 60/Pura 70)
    /// 选 Vulkan 直接闪退、模拟器 gfxstream 在 `vkQueueSubmit` 崩溃。
    #[cfg(any(target_os = "android", test))]
    fn android_auto_ladder() -> Vec<(&'static str, wgpu::Backends)> {
        vec![
            ("gles", wgpu::Backends::GL),
            ("vulkan", wgpu::Backends::VULKAN),
        ]
    }
}

/// Android 的 display 句柄(零大小标记,给 wgpu 建窗口 surface 用)。
///
/// wgpu 要求 `InstanceDescriptor::display` 是
/// `HasDisplayHandle + Debug + Send + Sync + 'static`。raw-window-handle
/// 为 Android 提供了**完全安全**的零大小构造器
/// [`raw_window_handle::DisplayHandle::android`],这里包一层以满足该约束。
///
/// 为什么需要:Android 的 GLES 后端必须能从 instance 拿到 display 才允许
/// `create_surface()`;不提供时 wgpu 报
/// 「No `DisplayHandle` is available to create this surface」。
#[derive(Clone, Copy, Debug, Default)]
pub struct AndroidNdkDisplay;

impl raw_window_handle::HasDisplayHandle for AndroidNdkDisplay {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(raw_window_handle::DisplayHandle::android())
    }
}

/// 已初始化的 GPU 上下文。
#[derive(Clone)]
pub struct GpuContext {
    /// Instance 必须比由它创建的 adapter/device 活得久。
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub adapter_info: AdapterSummary,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    /// 所选后端对应的原始枚举(报告/测试用)。
    pub backend: wgpu::Backend,
    /// `Rgba8Unorm` 是否支持 storage `read_write`(GPU 文本 pass 的前提;
    /// 不支持时文本走 CPU 合成回退)。
    pub text_storage: bool,
    /// 宿主外部画面(`Content`)的占位 `wgpu::Texture` 句柄。
    ///
    /// 外部画面只提供 `TextureView`(所有权在 E-mote 播放器),但 `TexRef`
    /// 需要一个可持有/克隆的 `wgpu::Texture`。采样永远走 `TexRef.view`
    /// (宿主 view),这张 1×1 纹理只做句柄占位;外部源的读回显式拒绝。
    external_stub: std::sync::Arc<std::sync::OnceLock<wgpu::Texture>>,
}

impl std::fmt::Debug for GpuContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuContext")
            .field("adapter", &self.adapter_info.name)
            .field("backend", &self.backend)
            .field("text_storage", &self.text_storage)
            .finish()
    }
}

impl GpuContext {
    /// 按 `options` 建 instance → adapter → device。
    ///
    /// 适配器名称过滤在 `enumerate_adapters` 上做;没有匹配时返回
    /// [`code::ADAPTER_UNAVAILABLE`],调用方应把它当作“显式 SKIP”而不是
    /// 崩溃或空跑。
    pub fn new(options: &DeviceOptions) -> Result<Self, Diag> {
        let backends = options.backends.unwrap_or(wgpu::Backends::PRIMARY);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = backends;
        if let Some(display) = options.display {
            descriptor = descriptor.with_display_handle(Box::new(display));
        }
        let instance = wgpu::Instance::new(descriptor);

        let adapter = if let Some(wanted) = options.adapter_name.as_deref() {
            select_adapter_by_name(&instance, backends, wanted)?
        } else {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: options.power_preference,
                force_fallback_adapter: options.force_fallback_adapter,
                compatible_surface: None,
                apply_limit_buckets: false,
            }))
            .map_err(|err| {
                Diag::fatal(code::ADAPTER_UNAVAILABLE, Boundary::Platform).with_detail(format!(
                    "request_adapter 失败(backends={}): {err}",
                    backends_name(backends)
                ))
            })?
        };

        let info = adapter.get_info();
        let adapter_info = AdapterSummary::from_info(&info);

        // GPU 文本 pass 需要 `Rgba8Unorm` 的 storage read-write;该格式能力
        // 属 adapter-specific,需同时启用对应 feature 才能建纹理/管线。
        let format_flags = adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .flags;
        let text_storage =
            format_flags.contains(wgpu::TextureFormatFeatureFlags::STORAGE_READ_WRITE);
        let features = if text_storage {
            adapter.features() & wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES
        } else {
            wgpu::Features::empty()
        };
        // `Limits::default()` 是**桌面**档(如
        // `max_storage_buffers_per_shader_stage = 8`),移动 GLES/Vulkan 1.0
        // 只保证 4:直接请求会被 `request_device` 拒绝,表现为「后端明明
        // 在,却连设备都建不出来」——Android 实测 Adreno 750 GLES 报
        // 「value 8 is better than allowed 4」,GLES 兜底整条路失效。
        // 这里把请求值收紧到适配器支持的范围(只降不升):能跑的适配器
        // 行为不变,移动适配器拿到它能给的最大值。
        let requested_limits = options.limits.clone();
        let limits = requested_limits
            .clone()
            .or_worse_values_from(&adapter.limits());
        if limits != requested_limits {
            log::warn!(
                target: "yu-render",
                "[wgpu] 适配器 {} 的 limits 低于请求值,已收紧: {} → {}",
                info.name,
                limits_summary(&requested_limits),
                limits_summary(&limits)
            );
        }
        // 启动即留一份完整选卡快照:现场排查「为什么选了这个后端 / 文本
        // 为什么走 CPU」只需要这一行 + 后面的 text-gpu 行。
        log::info!(
            target: "yu-render",
            "[wgpu] adapter={} backend={} device_type={} vendor={:#x} text_storage={} rgba8unorm={:?} limits[{}]",
            info.name,
            backend_name(info.backend),
            device_type_name(info.device_type),
            info.vendor,
            text_storage,
            format_flags,
            limits_summary(&limits)
        );
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("yu-backend-wgpu device"),
            required_features: features,
            required_limits: limits,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|err| {
            Diag::fatal(code::DEVICE, Boundary::Platform).with_detail(format!(
                "request_device 失败(adapter={} backend={}): {err}",
                info.name,
                backend_name(info.backend)
            ))
        })?;

        // wgpu 默认把未捕获的 GPU 错误升级成 panic(游戏直接冻结)。这里改成
        // **完整记录**(`{error:?}` 带资源与校验细节)后继续运行:显存/校验
        // 问题不该让整场游戏崩掉,而且默认处理器只打印一句 "Out of Memory",
        // 拿不到是哪个资源。致命性由调用方的 `checked_oom`/`checked` 作用域
        // 决定(那些会转成 Diag 并按 op 跳过)。
        device.on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| {
            log::error!(target: "yu-render", "[wgpu] uncaptured error: {error:?}");
        }));

        Ok(Self {
            instance,
            adapter,
            adapter_info,
            device,
            queue,
            backend: info.backend,
            text_storage,
            external_stub: std::sync::Arc::new(std::sync::OnceLock::new()),
        })
    }

    /// 外部画面内容的占位句柄(全进程单例;见字段注释)。
    pub fn external_stub(&self) -> wgpu::Texture {
        self.external_stub
            .get_or_init(|| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("yu-external-stub"),
                    size: wgpu::Extent3d {
                        width: 1,
                        height: 1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC
                        | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            })
            .clone()
    }

    /// `max_texture_dimension_2d`;所有离屏/屏幕目标都要先过这个门。
    pub fn max_texture_dimension_2d(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    /// 校验目标尺寸;超限返回 [`code::LIMIT`] 而不是让 wgpu panic。
    pub fn check_dimensions(&self, width: u32, height: u32, what: &str) -> Result<(), Diag> {
        if width == 0 || height == 0 {
            let detail = format!("{what} 尺寸为 {width}x{height},无法创建 GPU 目标");
            // 尺寸为 0 会让调用方按 op 跳过;没有这条日志时只能看到
            // `platform.gpu.target` 这个码,无法回答「是哪个目标、什么尺寸」。
            log::warn!(target: "yu-render", "[wgpu] {detail}");
            return Err(Diag::fatal(code::TARGET, Boundary::Platform).with_detail(detail));
        }
        let max = self.max_texture_dimension_2d();
        if width > max || height > max {
            let detail =
                format!("{what} 尺寸 {width}x{height} 超过 max_texture_dimension_2d={max}");
            log::warn!(target: "yu-render", "[wgpu] {detail}");
            return Err(Diag::fatal(code::LIMIT, Boundary::Platform).with_detail(detail));
        }
        Ok(())
    }

    /// 同时捕获 `Validation` 与 `OutOfMemory` 的创建作用域:两类错误都转
    /// [`Diag`](调用方按 op 跳过),不再让 wgpu 默认处理器 panic;日志带
    /// 具体资源与尺寸。
    ///
    /// 作用域必须嵌套 pop(先 Validation 后 OOM):只抓 OOM 会让同一次
    /// 创建里的校验错误逃逸成 panic(实测修 OOM 时引入的回归)。
    pub fn checked_oom<T>(&self, what: &str, f: impl FnOnce() -> T) -> Result<T, Diag> {
        let oom = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let value = f();
        let validation_error = pollster::block_on(validation.pop());
        if let Some(error) = validation_error {
            let _ = pollster::block_on(oom.pop());
            let detail = format!("{what}: {error}");
            // 调用方把 Diag 只投影成错误码(`platform.gpu.target`),原始
            // 校验/OOM 文本会丢失 —— 这里先留一条 WARN,现场才能定位。
            log::warn!(target: "yu-render", "[wgpu] 创建失败 {detail}");
            return Err(Diag::fatal(code::TARGET, Boundary::Platform).with_detail(detail));
        }
        match pollster::block_on(oom.pop()) {
            Some(error) => {
                let detail = format!("{what}: {error}");
                log::warn!(target: "yu-render", "[wgpu] 分配失败 {detail}");
                Err(Diag::fatal(code::TARGET, Boundary::Platform).with_detail(detail))
            }
            None => Ok(value),
        }
    }

    /// 在 wgpu 验证作用域里执行 `f`;验证错误转成 [`Diag`]。
    pub fn checked<T>(
        &self,
        code: &'static str,
        what: &str,
        f: impl FnOnce() -> T,
    ) -> Result<T, Diag> {
        let guard = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let value = f();
        match pollster::block_on(guard.pop()) {
            Some(err) => {
                let detail = format!("{what} 被 wgpu 拒绝: {err}");
                // 同 `checked_oom`:调用方会把 Diag 压成错误码,原始校验
                // 文本必须在这里留痕,否则 `platform.gpu.target` 无从定位。
                log::warn!(target: "yu-render", "[wgpu] {detail}");
                Err(Diag::fatal(code, Boundary::Platform).with_detail(detail))
            }
            None => Ok(value),
        }
    }
}

fn select_adapter_by_name(
    instance: &wgpu::Instance,
    backends: wgpu::Backends,
    wanted: &str,
) -> Result<wgpu::Adapter, Diag> {
    let wanted_lower = wanted.to_ascii_lowercase();
    let adapters = pollster::block_on(instance.enumerate_adapters(backends));
    let mut available = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let info = adapter.get_info();
        let display = format!("{} [{}]", info.name, backend_name(info.backend));
        if info.name.to_ascii_lowercase().contains(&wanted_lower) {
            return Ok(adapter);
        }
        available.push(display);
    }
    available.sort();
    Err(
        Diag::fatal(code::ADAPTER_UNAVAILABLE, Boundary::Platform).with_detail(format!(
            "没有名称包含 {wanted:?} 的适配器;可用: {}",
            if available.is_empty() {
                "(无)".to_string()
            } else {
                available.join(", ")
            }
        )),
    )
}

/// 稳定后端名(报告/环境变量共用)。
pub fn backend_name(backend: wgpu::Backend) -> &'static str {
    match backend {
        wgpu::Backend::Noop => "noop",
        wgpu::Backend::Vulkan => "vulkan",
        wgpu::Backend::Metal => "metal",
        wgpu::Backend::Dx12 => "dx12",
        wgpu::Backend::Gl => "gl",
        wgpu::Backend::BrowserWebGpu => "browser_webgpu",
    }
}

fn device_type_name(device_type: wgpu::DeviceType) -> &'static str {
    match device_type {
        wgpu::DeviceType::Other => "other",
        wgpu::DeviceType::IntegratedGpu => "integrated_gpu",
        wgpu::DeviceType::DiscreteGpu => "discrete_gpu",
        wgpu::DeviceType::VirtualGpu => "virtual_gpu",
        wgpu::DeviceType::Cpu => "cpu",
    }
}

/// 关键 limits 的短摘要(只列移动端最容易不达标的几项)。
///
/// 完整 `Debug` 有几十个字段,日志里读不出重点;真机定位只需要这四个
/// (`max_texture_dimension_2d` 决定画布上限,storage buffer/texture 数
/// 决定 GPU 文本与合成 pass,bind group 数决定多纹理绑定)。
fn limits_summary(limits: &wgpu::Limits) -> String {
    format!(
        "tex2d={} storage_buffers={} storage_textures={} bind_groups={}",
        limits.max_texture_dimension_2d,
        limits.max_storage_buffers_per_shader_stage,
        limits.max_storage_textures_per_shader_stage,
        limits.max_bind_groups
    )
}

fn backends_name(backends: wgpu::Backends) -> &'static str {
    if backends == wgpu::Backends::PRIMARY {
        "primary"
    } else if backends == wgpu::Backends::all() {
        "all"
    } else if backends == wgpu::Backends::DX12 {
        "dx12"
    } else if backends == wgpu::Backends::VULKAN {
        "vulkan"
    } else if backends == wgpu::Backends::GL {
        "gl"
    } else {
        "custom"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_backend_accepts_both_legacy_value_sets() {
        // CLI --wgpu-backend(旧 YURIS_WGPU_BACKEND)侧的取值。
        for value in ["dx12", "d3d12", "vulkan", "gl", "gles", "primary", "all"] {
            assert!(GpuBackend::parse(value).is_ok(), "`{value}` 应被接受");
        }
        // Android 配置侧的取值。
        for value in ["auto", "gles", "gl", "vulkan"] {
            assert!(GpuBackend::parse(value).is_ok(), "`{value}` 应被接受");
        }
        assert_eq!(GpuBackend::parse(""), Ok(GpuBackend::Auto));
        assert_eq!(GpuBackend::parse(" GLES "), Ok(GpuBackend::Gl));
    }

    #[test]
    fn gpu_backend_rejects_unknown_with_single_message() {
        let error = GpuBackend::parse("metal").unwrap_err();
        assert!(error.contains("auto|primary|dx12"), "文案要列全: {error}");
    }

    #[test]
    fn gpu_backend_roundtrips_through_as_str() {
        for backend in [
            GpuBackend::Auto,
            GpuBackend::Primary,
            GpuBackend::Dx12,
            GpuBackend::Vulkan,
            GpuBackend::Gl,
            GpuBackend::All,
        ] {
            assert_eq!(GpuBackend::parse(backend.as_str()), Ok(backend));
        }
    }

    #[test]
    fn android_auto_prefers_gles_then_vulkan() {
        let ladder = GpuBackend::android_auto_ladder();
        assert_eq!(ladder[0], ("gles", wgpu::Backends::GL));
        assert_eq!(ladder[1], ("vulkan", wgpu::Backends::VULKAN));
    }

    #[test]
    fn explicit_backend_yields_a_single_step_ladder() {
        // 显式选择不许静默换后端:回退链只能有它自己。
        assert_eq!(GpuBackend::Vulkan.ladder().len(), 1);
        assert_eq!(GpuBackend::Vulkan.ladder()[0].1, wgpu::Backends::VULKAN);
        assert_eq!(GpuBackend::Gl.ladder()[0].1, wgpu::Backends::GL);
        assert!(GpuBackend::Auto.backends().is_none(), "Auto 由平台定顺序");
        assert!(!GpuBackend::Auto.ladder().is_empty());
    }
}
