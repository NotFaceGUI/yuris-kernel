//! 渲染报告契约(两个后端字段语义一致)。

use crate::texture::AssetIssue;

/// 一种被跳过的操作(按 `(kind, reason, target)` 聚合计数)。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SkippedOp {
    /// `layer` / `group` / `transition` / `mask` / `copy` / `image`。
    pub kind: &'static str,
    /// 跳过原因(`OpStatus` 的稳定 code,或后端自身的原因)。
    pub reason: String,
    /// 操作目标图层/组(稳定显示形式)。
    pub target: String,
    /// 同一 key 在本帧的出现次数。
    pub count: u32,
}

/// 一帧渲染的阶段耗时(微秒)。
///
/// 与 [`RenderReport`] 分开:本结构只做性能取证,不参与逐计数对账。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderPhases {
    /// 呈现规划总时长。
    pub plan_us: u64,
    /// 规划其余部分。
    pub rest_us: u64,
    /// 顶点上传 + 命令编码。
    pub encode_us: u64,
    /// 屏幕读回。
    pub readback_us: u64,
    /// 读回之后的收尾。
    pub tail_us: u64,
    /// 本帧新上传纹理数。
    pub uploads: u64,
    /// 本帧上传字节。
    pub upload_bytes: u64,
    /// 其中资产首次解码的字节。
    pub upload_asset_bytes: u64,
    /// 本帧 draw call 数。
    pub draw_calls: u64,
    /// 本帧读回字节数。
    pub readback_bytes: u64,
    /// 本帧 GPU 纹理拷贝的读写总字节。
    pub copy_bytes: u64,
    /// 本帧 GPU 纹理拷贝次数。
    pub copy_count: u64,
    /// 本帧新建的快照纹理数。
    pub snapshot_alloc: u64,
    /// 本帧真实执行的表面像素 pass 数。
    pub surface_passes: u64,
    /// 本帧新上传的图层表面数(按 `(layer, version)` 版本变化)。
    pub layer_uploads: u64,
    /// 本帧上传的图层表面字节。
    pub layer_upload_bytes: u64,
}

/// 一帧的渲染摘要。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderReport {
    pub frame: u64,
    pub viewport_width: u32,
    pub viewport_height: u32,
    /// `CompositorFrame.layers` 数量(含不可见层)。
    pub layers: usize,
    /// 后端本帧逐层规划/同步的层数(wgpu 按 `CompositorFrame.active_layers`
    /// 子集;soft 逐层扫描全表,上报 `layers`)。
    pub active_layers: usize,
    pub visible_layers: usize,
    /// pass 总数(含空 pass)。
    pub passes: usize,
    /// 实际执行并写入 offscreen 表面的组 pass 数。
    pub offscreen_passes: usize,
    pub ops_total: usize,
    /// 真正执行(含完全在视口外、未写像素的操作)。
    pub ops_drawn: usize,
    pub skipped_ops_total: u32,
    pub skipped: Vec<SkippedOp>,
    /// 本帧执行失败的图像/复制目标层原始字节(`LayerId::as_bytes`),按字节
    /// 去重、稳定排序;用于回传/诊断(官方 `CGACT` 处理体不会把失败当作已执行)。
    pub failed_targets: Vec<Vec<u8>>,
    /// 本帧解析失败的资产(`asset.*`)。
    pub missing_assets: Vec<AssetIssue>,
    /// 本帧 `TextRun` 数量(全部未栅格化)。
    pub skipped_text: usize,
    /// 文本失败原因(去重、稳定排序)。
    pub text_diags: Vec<String>,
    pub filter_mag: &'static str,
    pub filter_min: &'static str,
    pub filter_mip: &'static str,
    /// `engine_settings` / `placeholder`。
    pub filter_source: &'static str,
    pub color_space: &'static str,
}
