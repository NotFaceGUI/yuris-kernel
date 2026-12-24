//! Android 原生窗口上屏器(实现 `yu_host_mobile::Presenter`)。
//!
//! 共享 blit 管线在 `yu_host_mobile::present_blit`;本模块只负责
//! `ANativeWindow_fromSurface` 的 JNI/NDK 边界与 wgpu surface 生命周期。

#![allow(unsafe_code)]

use yu_backend_wgpu::GpuContext;
use yu_host_mobile::Presenter;

/// 呈现错误(宿主只用于诊断,不回传 Java)。
#[derive(Debug)]
pub enum PresentError {
    Unsupported,
    NoNativeWindow,
    Surface(String),
    Acquire(String),
}

impl std::fmt::Display for PresentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PresentError::Unsupported => f.write_str("当前平台不支持原生窗口上屏"),
            PresentError::NoNativeWindow => f.write_str("ANativeWindow 取得失败"),
            PresentError::Surface(detail) => write!(f, "创建 surface 失败: {detail}"),
            PresentError::Acquire(detail) => write!(f, "取得呈现纹理失败: {detail}"),
        }
    }
}

impl std::error::Error for PresentError {}

/// 原生窗口上屏器。
pub struct NativePresenter {
    inner: inner::Inner,
    size: (u32, u32),
    presented_frames: u64,
}

impl NativePresenter {
    /// 用 Java `Surface`(JNI jobject)建立呈现器。
    ///
    /// # Safety
    ///
    /// `env` 必须是当前线程有效的 `JNIEnv` 指针,`surface` 必须是有效的
    /// `android.view.Surface` jobject。由 JNI 导出函数保证。
    pub unsafe fn from_java_surface(
        env: *mut jni::sys::JNIEnv,
        surface: jni::sys::jobject,
        gpu: &GpuContext,
    ) -> Result<Self, PresentError> {
        inner::Inner::new(env, surface, gpu).map(|inner| Self {
            inner,
            size: (0, 0),
            presented_frames: 0,
        })
    }

    /// 按窗口当前尺寸重建交换链。
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), PresentError> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        self.inner.resize(width, height)?;
        self.size = (width, height);
        Ok(())
    }

    /// 把引擎屏幕纹理呈现到窗口。
    pub fn present(
        &mut self,
        texture: &wgpu::Texture,
        id: u64,
        width: u32,
        height: u32,
    ) -> Result<(), PresentError> {
        self.inner.present(texture, id, width, height)?;
        self.presented_frames += 1;
        Ok(())
    }

    #[must_use]
    pub fn presented_frames(&self) -> u64 {
        self.presented_frames
    }

    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.size
    }
}

impl Presenter for NativePresenter {
    fn size(&self) -> (u32, u32) {
        NativePresenter::size(self)
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        NativePresenter::resize(self, width, height).map_err(|e| e.to_string())
    }

    fn present(
        &mut self,
        texture: &wgpu::Texture,
        id: u64,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        NativePresenter::present(self, texture, id, width, height).map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "android")]
mod inner {
    use super::PresentError;
    use yu_backend_wgpu::GpuContext;
    use yu_host_mobile::present_blit::PresentBlitter;

    pub struct Inner {
        /// 字段顺序即 drop 顺序:surface 必须先于 window 释放。
        surface: wgpu::Surface<'static>,
        #[allow(dead_code)]
        window: NativeWindow,
        device: wgpu::Device,
        queue: wgpu::Queue,
        config: wgpu::SurfaceConfiguration,
        blitter: PresentBlitter,
    }

    struct NativeWindow(*mut ndk_sys::ANativeWindow);

    unsafe impl Send for NativeWindow {}
    unsafe impl Sync for NativeWindow {}

    impl Drop for NativeWindow {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 指针来自 ANativeWindow_fromSurface,非空,且只释放一次。
                unsafe { ndk_sys::ANativeWindow_release(self.0) };
            }
        }
    }

    impl Inner {
        pub fn new(
            env: *mut jni::sys::JNIEnv,
            surface: jni::sys::jobject,
            gpu: &GpuContext,
        ) -> Result<Self, PresentError> {
            if env.is_null() || surface.is_null() {
                return Err(PresentError::NoNativeWindow);
            }
            // SAFETY: env/surface 由 JNI 导出函数传入且在本调用内有效。
            let raw = unsafe { ndk_sys::ANativeWindow_fromSurface(env, surface) };
            let window = NativeWindow(raw);
            if window.0.is_null() {
                return Err(PresentError::NoNativeWindow);
            }
            let raw_window_handle =
                raw_window_handle::RawWindowHandle::AndroidNdk(raw_window_handle::AndroidNdkWindowHandle::new(
                    std::ptr::NonNull::new(window.0.cast()).ok_or(PresentError::NoNativeWindow)?,
                ));
            // SAFETY: 句柄非空且在 surface 存活期间有效。
            let surface = unsafe {
                gpu.instance
                    .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                        raw_display_handle: Some(
                            raw_window_handle::RawDisplayHandle::Android(
                                raw_window_handle::AndroidDisplayHandle::new(),
                            ),
                        ),
                        raw_window_handle,
                    })
            }
            .map_err(|e| PresentError::Surface(e.to_string()))?;

            let caps = surface.get_capabilities(&gpu.adapter);
            if caps.formats.is_empty() {
                return Err(PresentError::Surface(format!(
                    "适配器 {} 不支持窗口 surface",
                    gpu.adapter_info.name
                )));
            }
            let format = caps
                .formats
                .iter()
                .copied()
                .find(|f| {
                    matches!(
                        f,
                        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                    )
                })
                .unwrap_or(caps.formats[0]);
            let (width, height) = (ndk_width(window.0).max(1), ndk_height(window.0).max(1));
            let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
                wgpu::PresentMode::Immediate
            } else if caps
                .present_modes
                .contains(&wgpu::PresentMode::AutoNoVsync)
            {
                wgpu::PresentMode::AutoNoVsync
            } else {
                caps.present_modes
                    .first()
                    .copied()
                    .unwrap_or(wgpu::PresentMode::Fifo)
            };
            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width,
                height,
                present_mode,
                desired_maximum_frame_latency: 1,
                alpha_mode: caps.alpha_modes[0],
                view_formats: vec![],
            };
            surface.configure(&gpu.device, &config);
            let blitter = PresentBlitter::new(&gpu.device, &gpu.queue, format);
            Ok(Self {
                surface,
                window,
                device: gpu.device.clone(),
                queue: gpu.queue.clone(),
                config,
                blitter,
            })
        }

        pub fn resize(&mut self, width: u32, height: u32) -> Result<(), PresentError> {
            if self.config.width == width && self.config.height == height {
                return Ok(());
            }
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.device, &self.config);
            Ok(())
        }

        pub fn present(
            &mut self,
            texture: &wgpu::Texture,
            id: u64,
            width: u32,
            height: u32,
        ) -> Result<(), PresentError> {
            let window = (
                ndk_width(self.window.0).max(1),
                ndk_height(self.window.0).max(1),
            );
            if window != (self.config.width, self.config.height) {
                self.resize(window.0, window.1)?;
            }
            let frame = match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    self.surface.configure(&self.device, &self.config);
                    match self.surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(frame)
                        | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
                        other => return Err(PresentError::Acquire(format!("{other:?}"))),
                    }
                }
                other => return Err(PresentError::Acquire(format!("{other:?}"))),
            };
            let view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            self.blitter.present(
                texture,
                id,
                width,
                height,
                &view,
                self.config.width,
                self.config.height,
            );
            self.queue.present(frame);
            Ok(())
        }
    }

    fn ndk_width(window: *mut ndk_sys::ANativeWindow) -> u32 {
        // SAFETY: 调用方保证 window 非空且有效。
        unsafe { ndk_sys::ANativeWindow_getWidth(window) }.max(0) as u32
    }

    fn ndk_height(window: *mut ndk_sys::ANativeWindow) -> u32 {
        // SAFETY: 同上。
        unsafe { ndk_sys::ANativeWindow_getHeight(window) }.max(0) as u32
    }
}

#[cfg(not(target_os = "android"))]
mod inner {
    use super::PresentError;
    use yu_backend_wgpu::GpuContext;

    pub struct Inner;

    impl Inner {
        pub fn new(
            _env: *mut jni::sys::JNIEnv,
            _surface: jni::sys::jobject,
            _gpu: &GpuContext,
        ) -> Result<Self, PresentError> {
            Err(PresentError::Unsupported)
        }

        pub fn resize(&mut self, _width: u32, _height: u32) -> Result<(), PresentError> {
            Err(PresentError::Unsupported)
        }

        pub fn present(
            &mut self,
            _texture: &wgpu::Texture,
            _id: u64,
            _width: u32,
            _height: u32,
        ) -> Result<(), PresentError> {
            Err(PresentError::Unsupported)
        }
    }
}
