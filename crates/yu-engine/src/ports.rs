//! L1 宿主端口:时钟 / 资产来源 / 平台服务 / 存档文件系统注入。
//!
//! 内核不直接依赖平台设备;宿主经 [`EngineOptions`](crate::engine::EngineOptions)
//! 注入这些端口。默认实现保持旧行为(系统时钟、原生存档 FS、无平台覆写)。

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

/// 单调时钟端口(`@_TIME` 逻辑帧时钟与实时 tick 用)。
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// 系统单调时钟(默认)。
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// 资产来源端口(宿主可覆写/代理游戏资产读取)。
pub trait AssetSource: Send + Sync {
    /// 读取一个资产/工程根文件的完整字节;`None` = 不存在/不可读。
    fn read(&self, key: &[u8]) -> Option<Vec<u8>>;
    fn exists(&self, key: &[u8]) -> bool {
        self.read(key).is_some()
    }
}

/// 平台服务端口:文件系统查询(供 `FILEINFO` 端口桥接)与 OS 关联查询。
pub trait PlatformSvc: Send + Sync {
    fn file_size(&self, path: &Path) -> Option<u64> {
        let _ = path;
        None
    }
    fn path_exists(&self, path: &Path) -> bool {
        let _ = path;
        false
    }
    fn is_dir(&self, path: &Path) -> bool {
        let _ = path;
        false
    }
    fn find_executable(&self, path: &Path) -> Option<Vec<u8>> {
        let _ = path;
        None
    }
}

/// `Arc<dyn Clock>` 包装(`EngineOptions` 需要 `Clone + Debug`)。
#[derive(Clone)]
pub struct ClockHandle(pub Arc<dyn Clock>);

impl std::fmt::Debug for ClockHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClockHandle")
    }
}

/// `Arc<dyn AssetSource>` 包装。
#[derive(Clone)]
pub struct AssetSourceHandle(pub Arc<dyn AssetSource>);

impl std::fmt::Debug for AssetSourceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AssetSourceHandle")
    }
}

/// `Arc<dyn PlatformSvc>` 包装。
#[derive(Clone)]
pub struct PlatformHandle(pub Arc<dyn PlatformSvc>);

impl std::fmt::Debug for PlatformHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlatformHandle")
    }
}
