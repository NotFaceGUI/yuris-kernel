//! YU-RIS E-mote 宿主:按图层装载 `.psb`、驱动 `EMOTE`/`EMOTEINFO`、
//! 每帧把角色画布注册给渲染器。
//!
//! # 与运行时的分工
//!
//! `yu_emote::EmoteStage` 拥有 Serica 玩家与动画语义;本 crate 只做 YU-RIS
//! 适配:图层键、资产探测、模型画布尺寸回填、请求参数具名映射、外部画面
//! 交接。`EmotePlayer` 是线程亲和的,全部调用都发生在引擎的 tick/render
//! 线程,不再引入 worker 线程。
//!
//! `.psb` 的纹理引用仍是 `TextureRef::Asset(key)`;渲染器按图层键查本宿主
//! 注册的实时画面,不新增 `Op`/帧契约字段。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use yu_emote::{
    EmoteArg, EmoteDevice, EmoteDeviceOptions, EmoteInfoRequest, EmotePlayer, EmoteRequest,
    EmoteStage, TARGET_FORMAT,
};
use yu_format::Codec;
use yu_gfx::{ImageFormat, LayerId, SizeU32};
use yu_log::{Boundary, Diag};
use yu_render_core::Surface;
use yu_rt::event::NamedArg;
use yu_rt::value::Value;
use yu_vfs::Mount;

/// `.psb` 装载后的画布:尺寸 = 模型屏幕尺寸。
struct LayerEntry {
    /// `CG[FILE]` 的层序号(同层换图/重建时换玩家)。
    seq: u64,
    /// 生成玩家的资产键(`TextureRef::Asset` 的原字节)。
    asset: Vec<u8>,
    /// `EmoteStage` 的键(图层 ID 的稳定十六进制形态)。
    key: String,
    /// 实际渲染目标尺寸(`dx_mode=0` 为脚本 CGACT 的源画布,
    /// `dx_mode!=0` 为屏幕尺寸 RT)。
    canvas: [u32; 2],
    /// GPU 模式的宿主渲染目标。
    texture: Option<wgpu::Texture>,
    /// 外部画面 id(同一玩家生命周期内稳定)。
    external_id: u64,
}

/// 一帧外部画面的 CPU/GPU 形态。
pub enum EmoteFrameImage {
    Gpu {
        id: u64,
        view: wgpu::TextureView,
        width: u32,
        height: u32,
    },
    Cpu {
        image: Arc<Surface>,
    },
}

/// 一帧外部画面(按图层)。
pub struct EmoteFrameTexture {
    /// gfx 图层 ID 原始字节。
    pub layer: Vec<u8>,
    /// `.psb` 资产键(渲染器的资产回退表)。
    pub asset: Vec<u8>,
    pub image: EmoteFrameImage,
}

/// Logical surface size the official engine stores on an E-mote layer.
///
/// `FUN_0040e02c` writes `layer+0x78 = layer+0x7c = 2` before creating the
/// player; `CGINFO[SX/SY]` (`0x43d872`/`0x43d888`) reads those fields
/// directly. The script's `MATH3D` layer centre `CX/CY` therefore resolves to
/// `1,1`, which is part of the official screen placement formula.
const EMOTE_LAYER_LOGICAL_SIZE: u32 = 2;

/// Per-frame layer pose consumed by the official E-mote renderer.
///
/// Evidence anchors (0.495 `yu-ris.exe`):
/// - `FUN_00413dc8` feeds layer `FX/FY` (`+0x1b0/+0x1b8`), `FBX`
///   (`+0x1c0`), `FRZ` (`+0x200`), `FMD` (`+0x208`) and `FEX/FEY`
///   (`+0x1e0/+0x1e8`) into `SetCoord` / `SetScale` / `SetRot` / `SetColor`
///   and the projection helper `FUN_004148e4`.
/// - `FUN_004148e4` builds a fixed D3D9 view/projection: a left-handed
///   look-at from the supplied offsets plus a 90-degree perspective matrix
///   (`_11 = H/W`, `_34 = 1`, `_44 = 0`), with `_11` negated. In D3D9 pixel
///   coordinates this maps a player vertex `(u, v)` to
///   `(-u + FX - FEX/200 + 0.5, +v + FY - FEY/200 - 0.5)`.
/// - `FUN_00414ba4` forces a kind-2 layer's own `FX/FY/FBX/FBY/FRZ` to
///   `0/0/100%/100%/0`, drawing the screen render target 1:1 across the
///   viewport (the host output is therefore blitted full-screen by renderers).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmoteLayerView {
    /// `FX / 100` (layer pixel position, script `@lx`).
    pub fx: f32,
    /// `FY / 100` (layer pixel position, script `@ly`).
    pub fy: f32,
    /// `FBX / 10000` (uniform display scale).
    pub scale: f32,
    /// Rotation in radians: `-FRZ * PI / 18000` (FRZ is degrees × 100).
    pub rotation: f32,
    /// `SetColor` payload (`0xRRGGBBAA`) when `FMD != 0x808080`; `None`
    /// applies the neutral multiplier `0x808080FF` so a retained player does
    /// not keep an older tint after the script restores brightness.
    pub color: Option<u32>,
}

impl Default for EmoteLayerView {
    fn default() -> Self {
        Self {
            fx: 0.0,
            fy: 0.0,
            scale: 1.0,
            rotation: 0.0,
            color: None,
        }
    }
}

/// E-mote 宿主配置。
#[derive(Clone)]
pub struct EmoteConfig {
    /// 默认视口尺寸(模型装载失败时的画布回退)。
    pub screen: [u32; 2],
    /// PSB body key;只从宿主配置/环境变量取,不硬编码。
    pub key: Option<u32>,
    /// 资产扩展名探测序(工程 `yscfg`)。
    pub probe_order: Vec<ImageFormat>,
    /// 脚本文本 codec(图层 ID / 时间线名 / DATA 串)。
    pub codec: Codec,
    /// 宿主注入的脚本 `@_DXMODE`。
    ///
    /// `0` = 脚本走 `CGACT[SIZE/SIZE2]` 缩放/摆放 E-mote 画布的分支
    /// (`es_Sprite.yst:8001`),宿主按大画布渲染由脚本定位;非 0 = 脚本把
    /// `FX/FY/FBX/FEX/FEY` 直接写给 E-mote 图层,宿主按屏幕尺寸 RT +
    /// `FUN_004148e4` 投影姿态渲染(`es_Sprite.yst:8052`)。
    pub dx_mode: u32,
}

/// 后端形态:wgpu 直接渲染到宿主纹理;soft 走 CPU 合成。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Gpu,
    Cpu,
}

/// E-mote 图层宿主。
pub struct EmoteHost {
    /// `None` = CPU 模式的设备尚未创建(首次 `.psb` 探测时才建,避免非
    /// E-mote 工程为无用的 wgpu 设备付启动时间)。
    stage: Option<EmoteStage>,
    mode: Mode,
    config: EmoteConfig,
    /// 用于创建宿主渲染目标的设备(E-mote 设备内部持有同一份句柄)。
    device: Option<wgpu::Device>,
    layers: BTreeMap<Vec<u8>, LayerEntry>,
    /// 资产键 → 首个存在的候选路径;`None` = 普通图像。
    asset_probe: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    frames: Vec<EmoteFrameTexture>,
    next_external: u64,
    last_now_ms: u32,
    capability: bool,
    diags: Vec<Diag>,
    unknown: BTreeSet<String>,
    warned_clear: BTreeSet<Vec<u8>>,
}

impl EmoteHost {
    /// GPU 模式:复用内核的 wgpu 设备/队列。
    pub fn new_gpu(
        device: wgpu::Device,
        queue: wgpu::Queue,
        config: EmoteConfig,
    ) -> Result<Self, Diag> {
        let options = EmoteDeviceOptions {
            screen: [config.screen[0].max(1), config.screen[1].max(1)],
            ..EmoteDeviceOptions::default()
        };
        let emote_device = EmoteDevice::new(device.clone(), queue, options)
            .map_err(|error| emote_diag("EmoteDevice::new", &error))?;
        Ok(Self::finish(
            Some(emote_device),
            Mode::Gpu,
            Some(device),
            config,
        ))
    }

    /// CPU 模式:首次探测到 `.psb` 时才建无窗口设备跑 Serica 的 CPU 合成。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_cpu(config: EmoteConfig) -> Result<Self, Diag> {
        Ok(Self::finish(None, Mode::Cpu, None, config))
    }

    /// WASM 目标没有 wgpu 设备创建能力:显式不可用。
    #[cfg(target_arch = "wasm32")]
    pub fn new_cpu(_config: EmoteConfig) -> Result<Self, Diag> {
        Err(Diag::recoverable("rt.emote.unsupported", Boundary::Domain)
            .with_detail("E-mote 在 wasm 目标没有可用的 wgpu 设备"))
    }

    /// CPU 模式首次装载时创建设备;GPU 模式在构造时已创建。
    fn ensure_stage(&mut self) -> Result<&mut EmoteStage, Diag> {
        if self.stage.is_none() {
            let options = EmoteDeviceOptions {
                screen: [self.config.screen[0].max(1), self.config.screen[1].max(1)],
                ..EmoteDeviceOptions::default()
            };
            let (device, _info) = EmoteDevice::headless(options)
                .map_err(|error| emote_diag("EmoteDevice::headless", &error))?;
            let mut stage = EmoteStage::new(device);
            stage.set_key(self.config.key);
            self.stage = Some(stage);
        }
        Ok(self.stage.as_mut().expect("stage just ensured"))
    }

    fn finish(
        emote_device: Option<EmoteDevice>,
        mode: Mode,
        device: Option<wgpu::Device>,
        config: EmoteConfig,
    ) -> Self {
        let stage = emote_device.map(|device| {
            let mut stage = EmoteStage::new(device);
            stage.set_key(config.key);
            stage
        });
        Self {
            stage,
            mode,
            config,
            device,
            layers: BTreeMap::new(),
            asset_probe: BTreeMap::new(),
            frames: Vec::new(),
            next_external: 1,
            last_now_ms: 0,
            capability: false,
            diags: Vec::new(),
            unknown: BTreeSet::new(),
            warned_clear: BTreeSet::new(),
        }
    }

    /// `CG[FILE]` 的 `.psb` 探测 + 玩家建立。
    ///
    /// 返回 `Some(canvas)` = 该资产是 E-mote 层(即使装载失败也标记,脚本
    /// 仍按 `CGINFO[TEX]==2` 走 E-mote 分支);`None` = 普通图像。
    pub fn probe_layer(
        &mut self,
        layer: &LayerId,
        seq: u64,
        asset: &[u8],
        _size: Option<SizeU32>,
        mount: &Mount,
    ) -> Option<SizeU32> {
        let key_bytes = layer.as_bytes().to_vec();
        if let Some(entry) = self.layers.get(&key_bytes) {
            if entry.seq == seq && entry.asset == asset {
                return Some(self.logical_size_for_canvas(entry.canvas));
            }
        }
        // 图层换图/重建:旧玩家必须先释放,不能继续按旧资产出画。
        self.remove_layer(&key_bytes);

        let path = self.psb_path(asset, mount)?;
        let logical = self.logical_size_for_failed_load();
        let bytes = match mount.open_path(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.push_diag(
                    "rt.emote.psb_read",
                    format!(
                        "PSB 读取失败 layer={} path={}: {error}",
                        layer.display(),
                        String::from_utf8_lossy(&path)
                    ),
                );
                return Some(logical);
            }
        };
        let key = layer_key(layer);
        let body_key = self.config.key;
        let mut canvas = [self.config.screen[0].max(1), self.config.screen[1].max(1)];
        let dx_mode = self.config.dx_mode;
        let loaded = self
            .ensure_stage()
            .map_err(|error| error.detail.clone())
            .and_then(|stage| {
                let model_canvas = stage
                    .load_with_key(key.clone(), &bytes, body_key)
                    .map_err(|error| error.to_string())?;
                if dx_mode == 0 {
                    // CGACT_SIZE path: the script scales/positions the whole
                    // source canvas using MATH3D's layer rectangle. Render the
                    // full character at 1:1 in a canvas with enough headroom
                    // (2x authored screenSize) so the script's source crop
                    // never clips limbs/head before scaling.
                    canvas = [
                        (model_canvas[0].max(1).saturating_mul(2)).max(1),
                        (model_canvas[1].max(1).saturating_mul(2)).max(1),
                    ];
                }
                stage.set_canvas(&key, canvas);
                if let Some(player) = stage.player_mut(&key) {
                    // Render the mirrored official view orientation here; the
                    // script's CGACT copy then places it in screen space.
                    player.set_output_flip_x(true);
                }
                Ok::<(), String>(())
            });
        match loaded {
            Ok(()) => {}
            Err(error) => {
                self.push_diag(
                    "rt.emote.psb_load",
                    format!(
                        "PSB 装载失败 layer={} asset={:?} key={:?}: {error}",
                        layer.display(),
                        String::from_utf8_lossy(asset),
                        self.config.key
                    ),
                );
                return Some(logical);
            }
        }
        let logical = self.logical_size_for_canvas(canvas);
        let texture = match self.mode {
            Mode::Gpu => match self.create_target(canvas) {
                Some(texture) => Some(texture),
                None => {
                    self.push_diag(
                        "rt.emote.target",
                        format!(
                            "E-mote 渲染目标创建失败 layer={} size={}x{}",
                            layer.display(),
                            canvas[0],
                            canvas[1]
                        ),
                    );
                    if let Some(stage) = self.stage.as_mut() {
                        let _ = stage.remove(&key);
                    }
                    return Some(logical);
                }
            },
            Mode::Cpu => None,
        };
        let external_id = self.next_external;
        self.next_external = self.next_external.wrapping_add(1).max(1);
        log::info!(
            target: "yu-emote",
            "[emote] player ready layer={} asset={:?} canvas={}x{} logical={}x{} external_id={}",
            layer.display(),
            String::from_utf8_lossy(asset),
            canvas[0],
            canvas[1],
            logical.width,
            logical.height,
            external_id
        );
        self.layers.insert(
            key_bytes,
            LayerEntry {
                seq,
                asset: asset.to_vec(),
                key,
                canvas,
                texture,
                external_id,
            },
        );
        Some(logical)
    }

    fn logical_size_for_canvas(&self, canvas: [u32; 2]) -> SizeU32 {
        if self.config.dx_mode == 0 {
            SizeU32 {
                width: canvas[0],
                height: canvas[1],
            }
        } else {
            SizeU32 {
                width: EMOTE_LAYER_LOGICAL_SIZE,
                height: EMOTE_LAYER_LOGICAL_SIZE,
            }
        }
    }

    fn logical_size_for_failed_load(&self) -> SizeU32 {
        if self.config.dx_mode == 0 {
            SizeU32 {
                width: self.config.screen[0].max(1).saturating_mul(2),
                height: self.config.screen[1].max(1).saturating_mul(2),
            }
        } else {
            SizeU32 {
                width: EMOTE_LAYER_LOGICAL_SIZE,
                height: EMOTE_LAYER_LOGICAL_SIZE,
            }
        }
    }

    /// 释放本帧已不存在的 E-mote 图层(玩家与宿主渲染目标一起回收)。
    ///
    /// `live` 必须包含**所有仍存在的 E-mote 图层**(含装载失败的层)。
    pub fn release_missing(&mut self, live: &BTreeSet<Vec<u8>>) {
        let dead: Vec<Vec<u8>> = self
            .layers
            .keys()
            .filter(|key| !live.contains(*key))
            .cloned()
            .collect();
        for key in dead {
            self.remove_layer(&key);
        }
    }

    fn remove_layer(&mut self, layer: &[u8]) {
        if let Some(entry) = self.layers.remove(layer) {
            if let Some(stage) = self.stage.as_mut() {
                let _ = stage.remove(&entry.key);
            }
        }
    }

    /// 推进时钟并渲染所有已装载角色,产出本帧外部画面。
    ///
    /// `views` carries each live layer's `FX/FY/FBX/FRZ/FMD` (see
    /// [`EmoteLayerView`]). Official `FUN_00413dc8` turns those fields into
    /// `SetCoord` / `SetScale` / `SetRot` / `SetColor`; `FUN_004148e4` then
    /// projects the player's centered coordinates into a screen-sized D3D9
    /// render target. The host reproduces that mapping on the Serica canvas:
    ///
    /// ```text
    /// official continuous screen (pixel centres at x+0.5):
    ///   X = -s*(cosθ ux - sinθ uy) + FX + 1.0
    ///   Y = +s*(sinθ ux + cosθ uy) + FY
    /// ```
    ///
    /// When `@_DXMODE != 0` the host renders this pose into the screen-sized
    /// target; renderers blit it full-screen 1:1 (`FUN_00414ba4`). When
    /// `@_DXMODE == 0` the script runs `CGACT_SIZE` instead: the host renders
    /// a 1:1 canonical canvas and lets the script scale/place it. Both modes
    /// flip the frame horizontally to match `FUN_004148e4`'s negated `_11`.
    pub fn prepare(
        &mut self,
        now_ms: u32,
        views: &BTreeMap<Vec<u8>, EmoteLayerView>,
    ) -> Result<(), Diag> {
        self.frames.clear();
        if let Some(stage) = self.stage.as_mut() {
            for (layer, view) in views {
                let Some(entry) = self.layers.get(layer) else {
                    continue;
                };
                let Some(player) = stage.player_mut(&entry.key) else {
                    continue;
                };
                if self.config.dx_mode == 0 {
                    // CGACT_SIZE path: script computes @lx/@ly/@zx with
                    // MATH3D using our returned source rectangle and copies the
                    // canvas with CGACT. Keep Serica at identity pose so the
                    // character sits un-scaled around the source canvas centre.
                    let origin = player.emote().origin();
                    player.set_scale(1.0);
                    player.set_rot(0.0);
                    player.set_coord(origin[0], origin[1]);
                } else {
                    let width = entry.canvas[0] as f32;
                    let height = entry.canvas[1] as f32;
                    player.set_scale(view.scale);
                    player.set_rot(view.rotation);
                    player.set_coord(width * 0.5 - view.fx - 1.0, view.fy - height * 0.5);
                }
                // Apply the current per-frame FMD colour. Neutral
                // (0x808080) is the player's default multiplier; reset it
                // explicitly so a retained player does not keep a previous
                // tint after the script restores brightness.
                let color = view.color.unwrap_or(0x8080_80ff);
                let _ = player.set_color(color, 0.0, 0.0);
            }
        }
        let dt = now_ms.saturating_sub(self.last_now_ms);
        self.last_now_ms = now_ms;
        if dt > 0 {
            if let Some(stage) = self.stage.as_mut() {
                if let Err(error) = stage.advance(dt as f32) {
                    self.push_diag("rt.emote.advance", format!("{}", error));
                }
            }
        }
        let entries: Vec<(Vec<u8>, String, Vec<u8>, u64, Option<wgpu::Texture>)> = self
            .layers
            .iter()
            .filter(|(layer, _)| views.contains_key(*layer))
            .map(|(layer, entry)| {
                (
                    layer.clone(),
                    entry.key.clone(),
                    entry.asset.clone(),
                    entry.external_id,
                    entry.texture.clone(),
                )
            })
            .collect();
        let mut rendered = false;
        for (layer, key, asset, external_id, texture) in entries {
            match self.mode {
                Mode::Gpu => {
                    let Some(texture) = texture else {
                        continue;
                    };
                    let result = self
                        .stage
                        .as_mut()
                        .map(|stage| stage.render(&key, &texture));
                    match result {
                        Some(Ok(stats)) => {
                            if !stats.native && self.warned_clear.insert(layer.clone()) {
                                self.push_diag(
                                    "rt.emote.cpu_fallback_clear",
                                    format!(
                                        "E-mote 图层 {} 走 CPU 合成回退:回退帧保留作者清屏色,                                         透明背景可能不正确(待对拍)",
                                        String::from_utf8_lossy(&layer)
                                    ),
                                );
                            }
                            rendered = true;
                            self.frames.push(EmoteFrameTexture {
                                layer,
                                asset,
                                image: EmoteFrameImage::Gpu {
                                    id: external_id,
                                    view: texture
                                        .create_view(&wgpu::TextureViewDescriptor::default()),
                                    width: texture.width(),
                                    height: texture.height(),
                                },
                            });
                        }
                        Some(Err(error)) => {
                            self.push_diag(
                                "rt.emote.render",
                                format!(
                                    "E-mote 渲染失败 layer={}: {error}",
                                    String::from_utf8_lossy(&layer)
                                ),
                            );
                        }
                        None => {}
                    }
                }
                Mode::Cpu => {
                    let result = self.stage.as_mut().map(|stage| stage.render_cpu(&key));
                    match result {
                        Some(Ok(image)) => {
                            if self.warned_clear.insert(layer.clone()) {
                                self.push_diag(
                                    "rt.emote.cpu_clear",
                                    format!(
                                        "E-mote 图层 {} 使用 CPU 合成:画面保留作者清屏色,                                         图层透明背景待对拍",
                                        String::from_utf8_lossy(&layer)
                                    ),
                                );
                            }
                            rendered = true;
                            self.frames.push(EmoteFrameTexture {
                                layer,
                                asset,
                                image: EmoteFrameImage::Cpu {
                                    image: Arc::new(Surface {
                                        width: image.width,
                                        height: image.height,
                                        rgba: image.rgba8,
                                    }),
                                },
                            });
                        }
                        Some(Err(error)) => {
                            self.push_diag(
                                "rt.emote.render_cpu",
                                format!(
                                    "E-mote CPU 渲染失败 layer={}: {error}",
                                    String::from_utf8_lossy(&layer)
                                ),
                            );
                        }
                        None => {}
                    }
                }
            }
        }
        if rendered {
            self.capability = true;
        }
        Ok(())
    }

    /// 本帧外部画面。
    pub fn frame_textures(&self) -> &[EmoteFrameTexture] {
        &self.frames
    }

    /// 运行时设备是否已建立(CPU 模式首次装载后才为 true)。
    pub fn is_available(&self) -> bool {
        self.stage.is_some()
    }

    /// `SYSTEMINFO[EMOTE]`:首个成功合成的外部画面之后为 true。
    pub fn capability(&self) -> bool {
        self.capability
    }

    /// 取走诊断(引擎并入统一日志)。
    pub fn take_diags(&mut self) -> Vec<Diag> {
        std::mem::take(&mut self.diags)
    }

    /// 应用一条 `EMOTE`(参数已按工程命令表具名)。
    pub fn apply(&mut self, command: &str, args: &[NamedArg]) -> Result<(), Diag> {
        if command != "EMOTE" {
            return Ok(());
        }
        let id = self.id_arg(args)?;
        let idno = args
            .iter()
            .find(|arg| arg.name == "IDNO")
            .and_then(|arg| arg.value.as_int())
            .unwrap_or(0);
        if idno != 0 && self.unknown.insert("IDNO".to_string()) {
            self.push_diag(
                "rt.emote.idno_unsupported",
                format!("EMOTE[IDNO={idno}]:多对象 PSB 不在当前适配范围,按单对象玩家处理"),
            );
        }
        let resolved = match &id {
            Some(bytes) => match self.find_layer(bytes) {
                Some((layer, key)) => Some((layer, key)),
                None => {
                    self.push_diag(
                        "rt.emote.player_missing",
                        format!(
                            "EMOTE 目标 `{}` 没有玩家(CG[FILE] 未建/创建失败)",
                            String::from_utf8_lossy(bytes)
                        ),
                    );
                    None
                }
            },
            None => None,
        };
        if id.is_some() && resolved.is_none() {
            return Ok(());
        }
        // 无 ID = 全局配置;PLAY/STOP/SKIP/VAR/DATA 必须有目标。
        if id.is_none()
            && args.iter().any(|arg| {
                matches!(
                    arg.name.as_str(),
                    "PLAY" | "STOP" | "SKIP" | "VAR" | "VAR2" | "DATA"
                )
            })
        {
            self.push_diag(
                "rt.emote.missing_id",
                "EMOTE 的 PLAY/STOP/SKIP/VAR/DATA 需要 ID;无 ID 时只应用全局配置".to_string(),
            );
        }

        let mut parse: Vec<(String, EmoteArg)> = Vec::new();
        if let Some((_, key)) = &resolved {
            parse.push(("ID".to_string(), EmoteArg::from(key.as_str())));
        }
        let mut var_names: Vec<Value> = Vec::new();
        let mut var_values: Vec<Value> = Vec::new();
        let mut extras: Vec<&NamedArg> = Vec::new();
        for arg in args {
            match arg.name.as_str() {
                "ID" | "IDNO" => {}
                "VAR" if arg.values.as_ref().is_some_and(|v| v.len() > 1) => {
                    var_names.extend(arg.values.clone().unwrap_or_default());
                }
                "VAR2" if arg.values.as_ref().is_some_and(|v| v.len() > 1) => {
                    var_values.extend(arg.values.clone().unwrap_or_default());
                }
                "DATA" | "MESH" | "QUE" | "WIND" | "WIND_START" | "WIND_GOAL" | "WIND_SPEED"
                | "WIND_POWMIN" | "WIND_POWMAX" => extras.push(arg),
                name => {
                    if let Some(arg) = emote_arg(&arg.value, self.config.codec) {
                        parse.push((name.to_string(), arg));
                    } else {
                        self.push_diag(
                            "rt.emote.arg_type",
                            format!("EMOTE[{name}] 参数类型无法转换"),
                        );
                    }
                }
            }
        }
        // `PLAY=2`/`RATIO` 的混合语义是 `yu-emote` 适配层的暂定映射
        // (待官方对拍);这里只按协议透传,不在内核扩散成通用语义。
        let request = match EmoteRequest::parse(parse.iter().map(|(k, v)| (k.as_str(), v.clone())))
        {
            Ok(request) => request,
            Err(error) => {
                self.push_diag("rt.emote.parse", format!("EMOTE 解析失败: {error}"));
                return Ok(());
            }
        };
        for name in &request.ignored {
            if self.unknown.insert(name.clone()) {
                self.push_diag(
                    "rt.emote.unknown_param",
                    format!("EMOTE 未知参数 `{name}`;按取证纪律记录一次,不猜语义"),
                );
            }
        }
        let apply = self
            .stage
            .as_mut()
            .map(|stage| stage.apply(&request).map(|_| ()));
        match apply {
            Some(Err(error)) => {
                self.push_diag("rt.emote.apply", format!("EMOTE 应用失败: {error}"));
            }
            Some(Ok(())) | None => {}
        }
        let Some((layer, key)) = resolved else {
            return Ok(());
        };
        let has_player = self
            .stage
            .as_ref()
            .and_then(|stage| stage.player(&key))
            .is_some();
        if !has_player {
            self.push_diag(
                "rt.emote.player_missing",
                format!("EMOTE 目标 `{}` 的玩家已释放", layer.display()),
            );
            return Ok(());
        }
        let fade_ms = args
            .iter()
            .find(|arg| arg.name == "TIME")
            .and_then(|arg| number(&arg.value))
            .unwrap_or(0.0) as f32;
        // `VARNUM` 限定批量元素数(官方只读 min(VARNUM, 数组长))。
        if let Some(count) = args
            .iter()
            .find(|arg| arg.name == "VARNUM")
            .and_then(|arg| integer(&arg.value))
            .and_then(|value| usize::try_from(value.max(0)).ok())
        {
            var_names.truncate(count);
            var_values.truncate(count);
        }
        let mut extra = None;
        let mut batch = None;
        if let Some(stage) = self.stage.as_mut() {
            if let Some(player) = stage.player_mut(&key) {
                extra = apply_extras(player, &extras, self.config.codec).err();
                batch =
                    apply_var_batch(player, &var_names, &var_values, fade_ms, self.config.codec)
                        .err();
            }
        }
        if let Some(error) = extra {
            self.push_diag("rt.emote.extra", error);
        }
        if let Some(error) = batch {
            self.push_diag("rt.emote.var_batch", error);
        }
        Ok(())
    }
}

fn apply_extras(
    player: &mut EmotePlayer,
    extras: &[&NamedArg],
    codec: Codec,
) -> Result<(), String> {
    for arg in extras {
        match arg.name.as_str() {
            "MESH" => {
                if let Some(value) = number(&arg.value) {
                    player.set_mesh_division_ratio(value as f32);
                }
            }
            "QUE" => {
                if let Some(value) = integer(&arg.value) {
                    player.set_queuing(value != 0);
                }
            }
            "WIND" => {
                if integer(&arg.value).is_some_and(|value| value == 0) {
                    player.stop_wind();
                } else {
                    let get = |name: &str| {
                        extras
                            .iter()
                            .find(|arg| arg.name == name)
                            .and_then(|arg| number(&arg.value))
                            .unwrap_or(1.0) as f32
                    };
                    player.start_wind(
                        extras
                            .iter()
                            .find(|arg| arg.name == "WIND_START")
                            .and_then(|arg| number(&arg.value))
                            .unwrap_or(0.007_812_5) as f32,
                        get("WIND_GOAL"),
                        get("WIND_SPEED"),
                        get("WIND_POWMIN"),
                        get("WIND_POWMAX"),
                    );
                }
            }
            "DATA" => {
                let Some(bytes) = bytes_of(&arg.value) else {
                    continue;
                };
                let text = codec
                    .decode(bytes, b"EMOTE[DATA]")
                    .map_err(|diag| format!("EMOTE[DATA] 解码失败: {diag}"))?;
                for (name, value) in parse_data(&text) {
                    player
                        .set_variable(&name, value)
                        .map_err(|error| format!("EMOTE[DATA] SetVariable: {error}"))?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `VAR`/`VAR2` 的批量元素(`VARNUM>1`)。`TIME` 毫秒 × 0.06 = 原生 tick。
fn apply_var_batch(
    player: &mut EmotePlayer,
    names: &[Value],
    values: &[Value],
    fade_ms: f32,
    codec: Codec,
) -> Result<(), String> {
    let count = names.len().min(values.len());
    if count == 0 {
        return Ok(());
    }
    let mut pairs: Vec<(String, f32)> = Vec::with_capacity(count);
    for (name, value) in names.iter().zip(values.iter()).take(count) {
        let Some(bytes) = bytes_of(name) else {
            continue;
        };
        let Ok(name) = codec.decode(bytes, b"EMOTE[VAR]") else {
            continue;
        };
        let Some(value) = number(value) else {
            continue;
        };
        pairs.push((name, value as f32));
    }
    if pairs.is_empty() {
        return Ok(());
    }
    if !fade_ms.is_finite() || fade_ms <= 0.0 {
        return player
            .set_variables(pairs.iter().map(|(name, value)| (name.as_str(), *value)))
            .map_err(|error| format!("EMOTE[VAR] 批量写入: {error}"));
    }
    let ticks = (fade_ms * 0.06).max(0.0);
    for (name, value) in pairs {
        player
            .set_variable_timed(&name, value, ticks, 0.0)
            .map_err(|error| format!("EMOTE[VAR] 淡入写入: {error}"))?;
    }
    Ok(())
}

impl EmoteHost {
    /// 回答 `EMOTEINFO`。
    pub fn query(&mut self, command: &str, args: &[NamedArg]) -> Result<Value, Diag> {
        if command != "EMOTEINFO" {
            return Ok(Value::Int(0));
        }
        let id = self.id_arg(args)?;
        let Some(id) = id else {
            return Ok(Value::Int(0));
        };
        let Some((layer, key)) = self.find_layer(&id) else {
            self.push_diag(
                "rt.emote.player_missing",
                format!(
                    "EMOTEINFO 目标 `{}` 没有玩家;按缺对象路径写 0",
                    String::from_utf8_lossy(&id)
                ),
            );
            return Ok(Value::Int(0));
        };
        let animation = args.iter().any(|arg| arg.name == "ANIMATION");
        let play = args.iter().any(|arg| arg.name == "PLAY");
        let label = args
            .iter()
            .find(|arg| arg.name == "LABEL")
            .and_then(|arg| bytes_of(&arg.value))
            .map(|bytes| self.config.codec.decode(bytes, b"EMOTEINFO[LABEL]"))
            .transpose()
            .map_err(|diag| diag)?;
        if animation {
            let request = EmoteInfoRequest {
                id: Some(key),
                animation: true,
                label: None,
                ignored: Vec::new(),
            };
            return match self.stage.as_ref().map(|stage| stage.query_info(&request)) {
                Some(Ok(answer)) => Ok(Value::Int(i64::from(answer.animation.unwrap_or(false)))),
                Some(Err(error)) => Err(emote_diag("EMOTEINFO[ANIMATION]", &error)),
                None => Ok(Value::Int(0)),
            };
        }
        if play {
            let Some(label) = label else {
                return Ok(Value::Int(0));
            };
            let request = EmoteInfoRequest {
                id: Some(key.clone()),
                animation: false,
                label: Some(label),
                ignored: Vec::new(),
            };
            return match self.stage.as_ref().map(|stage| stage.query_info(&request)) {
                Some(Ok(answer)) => Ok(Value::Int(i64::from(answer.label.unwrap_or(false)))),
                Some(Err(error)) => Err(emote_diag("EMOTEINFO[PLAY]", &error)),
                None => Ok(Value::Int(0)),
            };
        }
        if args.iter().any(|arg| arg.name == "LOOP") {
            let Some(label) = label else {
                return Ok(Value::Int(0));
            };
            let Some(player) = self.stage.as_ref().and_then(|stage| stage.player(&key)) else {
                return Ok(Value::Int(0));
            };
            return Ok(Value::Int(i64::from(player.is_loop_timeline(&label))));
        }
        if args.iter().any(|arg| arg.name == "DATA") {
            let Some(player) = self.stage.as_ref().and_then(|stage| stage.player(&key)) else {
                return Ok(Value::Int(0));
            };
            return Ok(Value::Str(data_string(player, self.config.codec)));
        }
        for arg in args {
            if !matches!(
                arg.name.as_str(),
                "ID" | "IDNO" | "LABEL" | "LET" | "ANIMATION" | "PLAY" | "LOOP" | "DATA"
            ) && self.unknown.insert(arg.name.clone())
            {
                self.push_diag(
                    "rt.emote.unknown_info",
                    format!(
                        "EMOTEINFO 未知字段 `{}`(目标 {});按官方缺字段路径写 0",
                        arg.name,
                        layer.display()
                    ),
                );
            }
        }
        Ok(Value::Int(0))
    }

    fn id_arg(&mut self, args: &[NamedArg]) -> Result<Option<Vec<u8>>, Diag> {
        Ok(args
            .iter()
            .find(|arg| arg.name == "ID")
            .and_then(|arg| bytes_of(&arg.value).map(|bytes| bytes.to_vec())))
    }

    fn find_layer(&self, id: &[u8]) -> Option<(LayerId, String)> {
        for key in normalize_layer_keys(id) {
            if let Some(entry) = self.layers.get(&key) {
                return Some((LayerId::new(key), entry.key.clone()));
            }
        }
        None
    }

    fn psb_path(&mut self, asset: &[u8], mount: &Mount) -> Option<Vec<u8>> {
        if let Some(hit) = self.asset_probe.get(asset) {
            return hit.clone();
        }
        let mut result = None;
        if has_image_extension(asset) && mount.exists_path(asset) {
            if ends_with_ignore_ascii_case(asset, b".psb") {
                result = Some(asset.to_vec());
            }
            self.asset_probe.insert(asset.to_vec(), result.clone());
            return result;
        }
        for format in &self.config.probe_order {
            let Some(ext) = format.extension() else {
                continue;
            };
            let mut path = asset.to_vec();
            path.extend_from_slice(ext.as_bytes());
            if mount.exists_path(&path) {
                if matches!(format, ImageFormat::Psb) {
                    result = Some(path);
                }
                break;
            }
        }
        self.asset_probe.insert(asset.to_vec(), result.clone());
        if result.is_none() {
            log::debug!(
                target: "yu-emote",
                "[emote] psb miss asset={:?} probe_order={:?}",
                String::from_utf8_lossy(asset),
                self.config.probe_order
            );
        }
        result
    }

    fn create_target(&self, canvas: [u32; 2]) -> Option<wgpu::Texture> {
        let device = self.device.as_ref()?;
        Some(device.create_texture(&wgpu::TextureDescriptor {
            label: Some("yu-emote layer target"),
            size: wgpu::Extent3d {
                width: canvas[0].max(1),
                height: canvas[1].max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        }))
    }

    fn push_diag(&mut self, code: &'static str, detail: String) {
        log::warn!(target: "yu-emote", "[emote] {detail}");
        self.diags
            .push(Diag::recoverable(code, Boundary::Domain).with_detail(detail));
    }
}

/// `EMOTE[ID=...]` → gfx 图层 key 候选。
///
/// 脚本 ID 常是 `SPLBUF1`;gfx 规范化路径是 `:/W0/SPLBUF1`。两个形态都试,
/// 兼容显式带窗口前缀的调用。
fn normalize_layer_keys(id: &[u8]) -> Vec<Vec<u8>> {
    if id.starts_with(b":/") {
        return vec![id.to_vec()];
    }
    let mut with_window = b":/W0/".to_vec();
    with_window.extend_from_slice(id);
    vec![with_window, id.to_vec()]
}

/// `EmoteStage` 的稳定键:图层 ID 原字节的十六进制形态。
fn layer_key(layer: &LayerId) -> String {
    let mut out = String::with_capacity(layer.as_bytes().len() * 2);
    for byte in layer.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn emote_arg(value: &Value, codec: Codec) -> Option<EmoteArg> {
    match value {
        Value::Int(value) => Some(EmoteArg::Int(*value)),
        Value::Float(value) => Some(EmoteArg::Float(*value)),
        Value::Str(bytes) => codec.decode(bytes, b"EMOTE arg").ok().map(EmoteArg::from),
    }
}

fn bytes_of(value: &Value) -> Option<&[u8]> {
    match value {
        Value::Str(bytes) => Some(bytes),
        Value::Int(_) | Value::Float(_) => None,
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Int(value) => Some(*value as f64),
        Value::Float(value) => Some(*value),
        Value::Str(_) => None,
    }
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Int(value) => Some(*value),
        Value::Float(value) if value.is_finite() && value.fract() == 0.0 => Some(*value as i64),
        Value::Float(_) | Value::Str(_) => None,
    }
}

fn has_image_extension(key: &[u8]) -> bool {
    [".png", ".bmp", ".jpg", ".gif", ".psb"]
        .iter()
        .any(|ext| ends_with_ignore_ascii_case(key, ext.as_bytes()))
}

fn ends_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack[haystack.len() - needle.len()..].eq_ignore_ascii_case(needle)
}

/// `EMOTEINFO[DATA]`:玩家变量序列化成 `label≠value*1000≠`。
///
/// 变量集合取全部变量(官方 getter 的循环范围未完全闭合);`EMOTE[DATA]`
/// 回写时等价,多写的变量值就是当前值。
fn data_string(player: &EmotePlayer, codec: Codec) -> Vec<u8> {
    let mut text = String::new();
    for index in 0..player.variable_count() {
        let Some(label) = player.variable_label_at(index) else {
            continue;
        };
        let Some(value) = player.get_variable(&label) else {
            continue;
        };
        text.push_str(&label);
        text.push('\u{2260}');
        text.push_str(&((value * 1000.0).round() as i64).to_string());
        text.push('\u{2260}');
    }
    codec.encode(&text, b"EMOTEINFO[DATA]").unwrap_or_default()
}

/// DATA 串解析:`名≠值≠名≠值…`;值 ÷ 1000,非数字项跳过。
fn parse_data(text: &str) -> Vec<(String, f32)> {
    let mut out = Vec::new();
    for pair in text.split('\u{2260}').collect::<Vec<_>>().chunks(2) {
        if pair.len() != 2 {
            break;
        }
        let name = pair[0].trim();
        if name.is_empty() {
            continue;
        }
        let Ok(value) = pair[1].trim().parse::<f32>() else {
            continue;
        };
        out.push((name.to_string(), value / 1000.0));
    }
    out
}

fn emote_diag(context: &str, error: &yu_emote::EmoteError) -> Diag {
    Diag::recoverable("rt.emote", Boundary::Domain).with_detail(format!("{context}: {error}"))
}
