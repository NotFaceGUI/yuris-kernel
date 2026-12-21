//! `FILEINFO` 宿主文件系统端口。
//!
//! `yu-rt` 不再直接调用 `std::fs`:`FILEINFO[EXIST/SIZE/FOLDER]` 经此端口
//! 查询宿主文件系统;默认实现 [`NativeHostFs`] 在非 wasm 目标保持与旧
//! 直连 `std::fs` 逐字节一致,无文件系统的平台可注入内存实现。

use std::path::Path;
use std::sync::Arc;

/// 宿主文件系统查询端口(同步,命令时刻语义)。
pub trait HostFs: Send + Sync {
    /// 文件字节数(非文件/不存在 = `None`;对应旧 `metadata().is_file()` 过滤)。
    fn size(&self, path: &Path) -> Option<u64>;
    fn exists(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    /// 文件关联可执行路径(`FILEINFO[RELATION]`;不支持 = `None`)。
    fn find_executable(&self, path: &Path) -> Option<Vec<u8>> {
        let _ = path;
        None
    }
}

/// 原生实现(桌面 / Android;wasm 无文件系统时恒缺失)。
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeHostFs;

impl HostFs for NativeHostFs {
    #[cfg(not(target_arch = "wasm32"))]
    fn size(&self, path: &Path) -> Option<u64> {
        std::fs::metadata(path)
            .ok()
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len())
    }
    #[cfg(target_arch = "wasm32")]
    fn size(&self, _path: &Path) -> Option<u64> {
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
    #[cfg(target_arch = "wasm32")]
    fn exists(&self, _path: &Path) -> bool {
        false
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
    #[cfg(target_arch = "wasm32")]
    fn is_dir(&self, _path: &Path) -> bool {
        false
    }
}

/// 端口句柄(便于存入 `Vm` 与宿主注入)。
#[derive(Clone)]
pub struct HostFsHandle(pub Arc<dyn HostFs>);

impl Default for HostFsHandle {
    fn default() -> Self {
        Self(Arc::new(NativeHostFs))
    }
}

impl HostFsHandle {
    pub fn new(fs: impl HostFs + 'static) -> Self {
        Self(Arc::new(fs))
    }
}
