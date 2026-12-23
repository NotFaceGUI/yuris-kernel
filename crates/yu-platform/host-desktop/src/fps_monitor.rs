//! 可选 FPS 监控共享内存导出(`--fps-monitor`)。
//!
//! 布局(64 字节,C ABI 小端):
//! - `+0  u32` magic   = [`FPS_MONITOR_MAGIC`]
//! - `+4  u32` version = [`FPS_MONITOR_VERSION`]
//! - `+8  u32` pid     = 写者进程 PID
//! - `+12 u32` reserved = 0
//! - `+16 u64` frame   = 宿主帧计数(每帧 volatile 写入一次)
//! - `+24..64` 保留
//!
//! 外部只读消费者:`tools/fps_monitor/fps_monitor.py --source shm`。
//! 未开启 `--fps-monitor` 时不创建映射;开启后每帧仅一次 8 字节存储。

/// 共享内存对象名(`Local\` 会话内命名空间)。
pub const FPS_MONITOR_MAPPING_NAME: &str = "Local\\yuris_kernel_fps_v1";
/// ASCII `"YRFP"` 小端。
pub const FPS_MONITOR_MAGIC: u32 = 0x5046_5259;
/// 布局版本。
pub const FPS_MONITOR_VERSION: u32 = 1;
/// 映射大小(字节)。
pub const FPS_MONITOR_BYTES: usize = 64;

/// 面向外部 FPS 监控工具的只读共享内存写者。
pub struct FpsMonitor {
    inner: platform::Writer,
}

impl FpsMonitor {
    /// 创建/打开命名共享内存并写入头信息。
    pub fn create() -> Result<Self, String> {
        platform::create().map(|inner| Self { inner })
    }

    /// 写入当前宿主帧计数(每帧一次,volatile 单字存储)。
    #[inline]
    pub fn set_frame(&self, frame: u64) {
        self.inner.set_frame(frame);
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        FPS_MONITOR_BYTES, FPS_MONITOR_MAGIC, FPS_MONITOR_MAPPING_NAME, FPS_MONITOR_VERSION,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    pub(super) struct Writer {
        mapping: windows_sys::Win32::Foundation::HANDLE,
        view: *mut core::ffi::c_void,
        frame_ptr: *mut u64,
    }

    impl Writer {
        #[inline]
        pub(super) fn set_frame(&self, frame: u64) {
            // SAFETY: frame_ptr 指向 64 字节映射内偏移 +16 的对齐 u64;
            // 写者是唯一写者,读侧只按 volatile/对齐读,单字存储原子。
            unsafe {
                std::ptr::write_volatile(self.frame_ptr, frame);
            }
        }
    }

    impl Drop for Writer {
        fn drop(&mut self) {
            // SAFETY: view 由 MapViewOfFile 返回且只释放一次;mapping 由
            // CreateFileMappingW 返回且只关闭一次。
            unsafe {
                if !self.view.is_null() {
                    UnmapViewOfFile(windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.view,
                    });
                }
                if self.mapping != INVALID_HANDLE_VALUE && !self.mapping.is_null() {
                    CloseHandle(self.mapping);
                }
            }
        }
    }

    pub(super) fn create() -> Result<Writer, String> {
        let name: Vec<u16> = FPS_MONITOR_MAPPING_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: name 是 NUL 结尾的 UTF-16;安全属性为默认;大小 64 字节。
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                FPS_MONITOR_BYTES as u32,
                name.as_ptr(),
            )
        };
        if mapping.is_null() {
            return Err(format!(
                "CreateFileMappingW({FPS_MONITOR_MAPPING_NAME}) 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: mapping 是刚创建/打开的有效句柄,请求读写映射 64 字节。
        let view = unsafe {
            MapViewOfFile(
                mapping,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                FPS_MONITOR_BYTES,
            )
        };
        if view.Value.is_null() {
            // SAFETY: mapping 有效且尚未转移所有权。
            unsafe {
                CloseHandle(mapping);
            }
            return Err(format!(
                "MapViewOfFile({FPS_MONITOR_MAPPING_NAME}) 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let base = view.Value as *mut u8;
        // SAFETY: 映射至少 64 字节且基址页对齐;按小端布局写头,
        // 最后写 magic 让读者据此判定头已就绪。
        unsafe {
            *(base.add(4) as *mut u32) = FPS_MONITOR_VERSION;
            *(base.add(8) as *mut u32) = GetCurrentProcessId();
            *(base.add(12) as *mut u32) = 0;
            *(base.add(16) as *mut u64) = 0;
            *(base.add(0) as *mut u32) = FPS_MONITOR_MAGIC;
        }
        // SAFETY: 映射至少 64 字节且基址页对齐;base.add(16) 仍在映射内。
        let frame_ptr = unsafe { base.add(16) as *mut u64 };
        Ok(Writer {
            mapping,
            view: view.Value,
            frame_ptr,
        })
    }
}

#[cfg(not(windows))]
mod platform {
    pub(super) struct Writer;

    impl Writer {
        #[inline]
        pub(super) fn set_frame(&self, _frame: u64) {}
    }

    pub(super) fn create() -> Result<Writer, String> {
        Err("fps monitor 共享内存导出仅支持 Windows".to_string())
    }
}
