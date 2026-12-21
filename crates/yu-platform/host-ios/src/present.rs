//! iOS 上屏端口(占位)。
//!
//! Metal 零拷贝上屏尚未实现:`yu_ios_attach_layer` 固定返回
//! [`UNSUPPORTED`],当前由 `yu_ios_copy_frame` 提供 RGBA 帧回退。
//!
//! # 接线步骤(需 macOS/iOS SDK 验证)
//!
//! 1. 在平台边界接入 `wgpu::SurfaceTargetUnsafe::CoreAnimationLayer`;
//!    `CAMetalLayer` 由 Swift 壳持有,生命周期必须先于渲染器释放。
//! 2. 复用 `yu_host_mobile::present_blit` 的 shader/管线/采样器/绑定组,
//!    不复制 Android 宿主实现。
//! 3. present 回调在渲染线程,UIKit 操作回主线程。
//! 4. 验证:首帧像素与 RGBA 回退路径一致,再对照 `Immediate`/`AutoNoVsync`
//!    帧率。

/// `yu_ios_attach_layer` 的返回码:未接线。
pub const UNSUPPORTED: &str = "iOS Metal 上屏尚未接线: 需在平台边界以 wgpu \
SurfaceTargetUnsafe::CoreAnimationLayer 建 surface;当前 iOS 上屏未实现(非产品),\
可经 yu_ios_copy_frame 拉 RGBA";
