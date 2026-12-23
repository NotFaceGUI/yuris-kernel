//! 资产图像头解析(兼容薄层)。
//!
//! 唯一实现位于 [`yu_format::image_header::dimensions`];VM 的
//! `CGINFO[SX/SY]` 尺寸探测与渲染格式识别共用同一份头部解析。

/// 从图像字节头返回 `(width, height)`;无法识别/截断返回 `None`。
pub(crate) fn pixel_size(bytes: &[u8]) -> Option<(u32, u32)> {
    yu_format::image_header::dimensions(bytes)
}
