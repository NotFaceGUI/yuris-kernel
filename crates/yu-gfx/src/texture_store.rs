//! 纹理解析:资产 key → `yu-vfs` 字节 → `image` 解码 → RGBA8。
//!
//! 扩展名探测顺序来自 [`CompositorFrame::image_probe_order`]
//! (`yu_gfx::CompositorFrame::image_probe_order`),不做任何内置假设。
//! 探测候选按顺序检查 `DataSource::exists`;**第一个存在的候选胜出**;
//! 该候选解码失败即视为该资产失败(与引擎“找到文件后加载”一致),不再
//! 回退到后续扩展名。若 key 自带扩展名,先尝试原 key。
//!
//! 失败一律产生 `asset.*` 诊断:
//!
//! | code | 含义 |
//! |---|---|
//! | `asset.missing` | 所有探测候选都不存在 |
//! | `asset.decode` | 找到字节但 `image` 解码失败 |
//! | `asset.unsupported` | 引擎格式码有定义但无解码器(`.psb`/未知码) |

use rustc_hash::{FxHashMap, FxHashSet};

use yu_gfx::{ImageFormat, TextureRef};
use yu_log::{Boundary, Diag, Severity};
use yu_vfs::{Codec, DataSource, EntryKind, LookupKey};

use crate::tuning::RenderTuning;
#[cfg(target_os = "android")]
use crate::tuning::PngBackend;

/// `asset.*` 诊断码。
pub mod code {
    /// 所有探测候选都不存在。
    pub const MISSING: &str = "asset.missing";
    /// 找到文件但解码失败。
    pub const DECODE: &str = "asset.decode";
    /// 格式已识别但没有解码器(PSB/未知码)。
    pub const UNSUPPORTED: &str = "asset.unsupported";
    /// `YMV` 影片容器/帧不合法(魔数、表越界、帧号越界)。
    pub const MOVIE: &str = "asset.movie";
}

/// 一张已解码的 RGBA8 纹理(行优先、无预乘)。
use crate::texture::{normalize_transparent_alpha_zero, Texture};

fn texture_from_rgba8(img: image::RgbaImage) -> Texture {
    Texture {
        width: img.width(),
        height: img.height(),
        rgba: img.into_raw(),
    }
}

/// 一次资产失败(报告/摘要用;与 `yu_log::Diag` 内容一致)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetIssue {
    /// 原始 `TextureRef::Asset` key(CP932 字节,未做扩展名探测)。
    pub key: Vec<u8>,
    /// `asset.*` 码。
    pub code: String,
    /// 人类可读细节(含尝试过的候选项)。
    pub detail: String,
}

impl AssetIssue {
    /// 稳定显示形式:可打印 ASCII 原样,其余字节 `\xNN`。
    pub fn key_display(&self) -> String {
        display_bytes(&self.key)
    }
}

/// 失败缓存条数上限(失败条目字节 0,不受像素预算约束)。
const MAX_FAILED_CACHE_ENTRIES: usize = 4096;

/// 缓存键:`Rc<[u8]>`。插入路径只构造一次(缓存表/`fresh`/`resolved`
/// 共享同一份句柄),克隆是 O(1);查询仍用 `&[u8]`(`Borrow<[u8]>`)。
type CacheKey = std::rc::Rc<[u8]>;

/// 缓存条目。
struct Cached {
    /// 实际命中的探测路径(缺失时 `None`)。注入/影片路径与缓存键共享
    /// 同一份 `Rc`;普通解码路径是展开后的候选名,单独一份。
    resolved: Option<CacheKey>,
    /// 已解码纹理。存 `Rc`:CPU 图像加工的源可以零拷贝共享(`resolve_shared`)。
    result: Result<std::sync::Arc<Texture>, Diag>,
}

/// `cache` 表条目 = [`Cached`] + 预算/LRU/版本/问题摘要记账。
///
/// 记账与内容放在同一条目里(旧实现另有 `meta`/`inserted` 两张同键表):
/// 命中路径一次 `get_mut` 就能同时推进 LRU 并取纹理,插入路径也只需克隆
/// 一次 key。`bytes/used/inserted` 的语义与旧表逐项一致:
/// - `bytes`:像素字节(失败条目 0;字节预算只回收 >0);
/// - `used`:最近访问序(`touch`/插入推进;淘汰排序依据);
/// - `inserted`:最近一次内容写入的序号(`touch` 不改;`generation()` 用)。
struct Entry {
    cached: Cached,
    bytes: usize,
    used: u64,
    inserted: u64,
    /// 失败条目的问题摘要(首次失败时构造一次,之后 `Rc` 共享给本帧
    /// `issues`;旧实现每帧每失败项都克隆 key/code/detail)。
    issue: Option<std::rc::Rc<AssetIssue>>,
}

/// 预取 worker 的一条解码请求。
///
/// 读包仍在主线程(`DataSource` 不是 `Send`),worker 只负责 CPU 解码 ——
/// 解码是 `preload` 耗时的绝对大头(见 `decode_with_image` 注释:实测 >95%)。
/// 这样既不共享 VFS,也不改变任何一帧的像素。
struct PrefetchJob {
    key: Vec<u8>,
    resolved: Vec<u8>,
    bytes: Vec<u8>,
}

/// 预取 worker 的解码结果。
struct PrefetchDone {
    key: Vec<u8>,
    resolved: Vec<u8>,
    result: Result<Texture, String>,
}

/// 预取池条目(`Rc` 共享给缓存时零拷贝)。
struct Prefetched {
    tex: std::sync::Arc<Texture>,
    resolved: Vec<u8>,
    used: u64,
}

/// 持久解码线程 + 待完成集合。
///
/// `RenderTuning.prefetch` 时才创建;关闭时整个结构不存在,
/// `TextureStore` 的行为与未引入预取前完全一致。
struct PrefetchWorker {
    /// `Option` 只为 `Drop` 时主动断开:发送端全丢 ⇒ worker 的 `recv` 退出。
    jobs: Option<std::sync::mpsc::Sender<PrefetchJob>>,
    done: std::sync::mpsc::Receiver<PrefetchDone>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 已提交、尚未取回结果的 key。
    pending: FxHashSet<Vec<u8>>,
}

impl Drop for PrefetchWorker {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 同时挂起的预取上限:防止一次脚本扫描把整章资产全塞进队列。
const PREFETCH_MAX_PENDING: usize = 32;

/// 纹理解析 + 缓存。
///
/// 缓存键是原始资产 key,因此同一 key 的重复引用只解码一次。失败的条目也
/// 缓存,避免每帧重复探测;`begin_frame()` 清空“本帧问题清单”,但保留缓存。
pub struct TextureStore {
    source: Box<dyn DataSource>,
    codec: Codec,
    probe_order: Vec<ImageFormat>,
    cache: FxHashMap<CacheKey, Entry>,
    /// 本帧已记录的资产问题(`(key, code)` → 摘要)。值存 `Rc`,失败条目
    /// 在缓存里复用同一份。
    issues: FxHashMap<(Vec<u8>, std::borrow::Cow<'static, str>), std::rc::Rc<AssetIssue>>,
    solid: Texture,
    decoded: u64,
    /// 本帧解码耗时/字节(VFS 读 + 图像解码;`begin_frame` 清零)。
    ///
    /// 首次显示角色/立绘时的卡顿主要在这里(磁盘 + PNG 解码),它发生在
    /// `plan` 里,和 MERGE 合成混在一起看不出来 ⇒ 单独记账。
    decode_us: u64,
    decode_bytes: u64,
    /// 缓存像素预算(字节;0 = 不限制)。只回收**无外部引用**的条目
    /// (图层/快照仍在用的纹理不会被踢掉)。
    budget_bytes: usize,
    /// 当前缓存内像素字节。
    resident_bytes: usize,
    /// 访问/插入时钟(LRU)。
    clock: u64,
    /// 缓存内“字节为 0”的条目数(失败/缺失条目)。
    ///
    /// 失败条目不受像素预算约束,单独限条数;维护计数后,未超限时
    /// [`Self::enforce_failed_cap`] 一次扫描都不做(旧实现每帧遍历
    /// 全部缓存条目并克隆 key 才能知道是否超限)。
    failed_entries: usize,
    /// `TRIM` 的 alpha 包围盒缓存(`资产 key → mask → 边界`)。
    ///
    /// 资产像素在解码时就在 CPU 上,边界是固有属性 ⇒ 算一次即可。
    /// `TRIM` 因此不必把 GPU 纹理整张读回(移动端 TBDR 上那一步
    /// 实测 100~291ms/次,是「角色一出来就卡」的直接原因)。
    ///
    /// 外层按 `Vec<u8>` 键支持 `Borrow<[u8]>` 查询:命中路径零 key 分配
    /// (旧实现每次命中都要 `(key.to_vec(), mask)` 各分配一次)。
    trim_bounds: FxHashMap<Vec<u8>, FxHashMap<i64, Option<(u32, u32, u32, u32)>>>,
    /// 本帧新插入的 key(预算执行时豁免;防止预热批次在渲染前被回收)。
    fresh: FxHashSet<CacheKey>,
    /// 已回收条目数(诊断)。
    evicted: u64,
    /// 待后端释放 GPU 纹理的资产 key(见 [`Self::take_evicted_keys`])。
    evicted_keys: Vec<Vec<u8>>,
    /// 超预算且无可回收条目时只告警一次(回落到预算内后复位)。
    budget_warned: bool,
    /// 编码不一致时的唯一同名回退(默认开;`RenderTuning.asset_name_fallback`
    /// 可关)。只影响“原始字节 miss 且 Unicode 唯一匹配”的情形。
    name_fallback: bool,
    /// 走了名称编码回退的解析次数(诊断)。
    name_fallback_hits: u64,
    /// `YMV` 每个资产**最近解析的帧号**(只保留一帧,见 [`Self::movie_frame`])。
    movie_keeper: FxHashMap<Vec<u8>, u32>,
    /// `YMV` **常驻容器**缓存(键 = `YMV[FILE]` 原字节)。
    ///
    /// 官方在 `YMV[FILE]` 时一次性读入并解混淆全部平面,之后换帧只切段;
    /// 这里同样只读一次包。`Rc` 共享,克隆 O(1);缺失/坏容器也缓存,
    /// 避免每帧重读重解析。
    movies: FxHashMap<Vec<u8>, MovieSlot>,
    /// 预取 worker(`tuning.prefetch` 才存在;默认关闭)。
    prefetch: Option<PrefetchWorker>,
    /// 本实例的运行参数(预取/缓存/PNG 后端/诊断;宿主经
    /// `EngineOptions.tuning` 注入,不再读进程环境变量)。
    tuning: RenderTuning,
    /// 已解码、尚未被主缓存采用的纹理(独立预算,LRU 淘汰)。
    prefetch_pool: FxHashMap<Vec<u8>, Prefetched>,
    prefetch_bytes: usize,
    prefetch_budget_bytes: usize,
    prefetch_clock: u64,
    /// 预取命中(从池提升进主缓存)次数。
    prefetch_hits: u64,
    /// worker 完成但结果未被采用(已缓存/超预算)的数量。
    prefetch_dropped: u64,
    /// worker 解码失败的数量(失败不入池,主路径照常重试并产诊断)。
    prefetch_errors: u64,
}

/// 一个影片资产的常驻状态(见 [`TextureStore::movie_container`])。
#[derive(Clone)]
enum MovieSlot {
    /// 资产不存在(两种候选都没命中)。
    Missing,
    /// 已解析并解混淆的容器。
    Ready {
        /// 命中的资产路径(诊断用)。
        path: Vec<u8>,
        container: std::rc::Rc<yu_format::ymv::DecryptedYmv>,
    },
    /// 文件存在但不是合法 `YSMV`(诊断随槽位缓存,只报一次)。
    Broken {
        path: Vec<u8>,
        code: String,
        detail: String,
    },
}

impl TextureStore {
    /// 本帧资产解码耗时(微秒)与像素字节。
    #[must_use]
    pub fn decode_stats(&self) -> (u64, u64) {
        (self.decode_us, self.decode_bytes)
    }
    /// 用缺省运行参数构造(独立示例/测试用;引擎走
    /// [`Self::new_with_tuning`],由 `EngineOptions.tuning` 注入)。
    pub fn new(source: Box<dyn DataSource>, codec: Codec, probe_order: Vec<ImageFormat>) -> Self {
        Self::new_with_tuning(source, codec, probe_order, RenderTuning::default())
    }

    /// 用宿主给定的运行参数构造。
    ///
    /// 预取 worker 必须在构造时启动(解码线程持有配置),所以预取开关、
    /// 预算、PNG 后端等全部从 `tuning` 读取,不再有环境变量分支。
    pub fn new_with_tuning(
        source: Box<dyn DataSource>,
        codec: Codec,
        probe_order: Vec<ImageFormat>,
        tuning: RenderTuning,
    ) -> Self {
        let prefetch = if tuning.prefetch {
            match Self::spawn_prefetch_worker(tuning) {
                Ok(worker) => Some(worker),
                Err(err) => {
                    log::warn!(
                        target: "yu-render",
                        "[asset] prefetch worker 启动失败,退回全同步装载: {err}"
                    );
                    None
                }
            }
        } else {
            None
        };
        Self {
            source,
            codec,
            probe_order,
            cache: FxHashMap::default(),
            issues: FxHashMap::default(),
            solid: Texture::solid_black_1x1(),
            decoded: 0,
            decode_us: 0,
            decode_bytes: 0,
            budget_bytes: tuning.asset_cache_mb.saturating_mul(1024 * 1024),
            resident_bytes: 0,
            clock: 0,
            failed_entries: 0,
            trim_bounds: FxHashMap::default(),
            fresh: FxHashSet::default(),
            evicted: 0,
            evicted_keys: Vec::new(),
            budget_warned: false,
            name_fallback: tuning.asset_name_fallback,
            name_fallback_hits: 0,
            movie_keeper: FxHashMap::default(),
            movies: FxHashMap::default(),
            prefetch,
            tuning,
            prefetch_pool: FxHashMap::default(),
            prefetch_bytes: 0,
            prefetch_budget_bytes: tuning.prefetch_mb.saturating_mul(1024 * 1024),
            prefetch_clock: 0,
            prefetch_hits: 0,
            prefetch_dropped: 0,
            prefetch_errors: 0,
        }
    }

    fn spawn_prefetch_worker(tuning: RenderTuning) -> std::io::Result<PrefetchWorker> {
        let (job_tx, job_rx) = std::sync::mpsc::channel::<PrefetchJob>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<PrefetchDone>();
        let handle = std::thread::Builder::new()
            .name("yu-asset-prefetch".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let result = std::panic::catch_unwind(|| decode_asset_cached(&job.bytes, tuning))
                        .unwrap_or_else(|_| Err("预取解码线程 panic".to_string()));
                    if done_tx
                        .send(PrefetchDone {
                            key: job.key,
                            resolved: job.resolved,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(PrefetchWorker {
            jobs: Some(job_tx),
            done: done_rx,
            handle: Some(handle),
            pending: FxHashSet::default(),
        })
    }

    /// 预取是否生效(`RenderTuning.prefetch` 且 worker 启动成功)。
    #[must_use]
    pub fn prefetch_enabled(&self) -> bool {
        self.prefetch.is_some()
    }

    /// 测试/宿主显式开关预取(默认跟随 `RenderTuning.prefetch`)。
    pub fn set_prefetch_enabled(&mut self, enabled: bool) {
        if enabled == self.prefetch.is_some() {
            return;
        }
        if enabled {
            match Self::spawn_prefetch_worker(self.tuning) {
                Ok(worker) => self.prefetch = Some(worker),
                Err(err) => log::warn!(
                    target: "yu-render",
                    "[asset] prefetch worker 启动失败,保持全同步装载: {err}"
                ),
            }
        } else {
            self.prefetch = None;
            self.prefetch_pool.clear();
            self.prefetch_bytes = 0;
        }
    }

    /// 预取池字节预算(0 = 不保留预取结果)。
    pub fn set_prefetch_budget_bytes(&mut self, bytes: usize) {
        self.prefetch_budget_bytes = bytes;
        self.evict_prefetch();
    }

    /// 预取诊断:`(命中, 丢弃, 解码失败, 池内字节, 挂起数)`。
    #[must_use]
    pub fn prefetch_stats(&self) -> (u64, u64, u64, usize, usize) {
        (
            self.prefetch_hits,
            self.prefetch_dropped,
            self.prefetch_errors,
            self.prefetch_bytes,
            self.prefetch.as_ref().map_or(0, |w| w.pending.len()),
        )
    }

    /// 提交一批**可能要用**的资产 key。
    ///
    /// 只读取原始字节并交给后台解码;不写 `cache`、不改诊断、不改 GPU。
    /// 已缓存/已在预取池/已在队列中的 key 跳过。读包失败(缺资产/坏路径)
    /// 直接忽略 —— 真正的 `CG[FILE]` 到来时仍按原路径产 `asset.*`。
    /// 返回本次提交的 key 数。
    pub fn prefetch_request(&mut self, keys: &[Vec<u8>]) -> u64 {
        if self.prefetch.is_none() {
            return 0;
        }
        self.drain_prefetch();
        let mut queued = 0u64;
        for key in keys {
            if self.cache.contains_key(key.as_slice()) || self.prefetch_pool.contains_key(key) {
                continue;
            }
            let Some(worker) = self.prefetch.as_ref() else {
                break;
            };
            if worker.pending.contains(key) {
                continue;
            }
            if worker.pending.len() >= PREFETCH_MAX_PENDING {
                break;
            }
            let (resolved, bytes) = match self.read_source(key) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let Some(worker) = self.prefetch.as_mut() else {
                break;
            };
            let sent = worker
                .jobs
                .as_ref()
                .is_some_and(|jobs| jobs.send(PrefetchJob {
                    key: key.clone(),
                    resolved,
                    bytes,
                }).is_ok());
            if sent {
                worker.pending.insert(key.clone());
                queued += 1;
            }
        }
        queued
    }

    /// 取回已完成的后台解码结果,放进预取池(非阻塞)。
    fn drain_prefetch(&mut self) {
        if self.prefetch.is_none() {
            return;
        }
        let mut done = Vec::new();
        if let Some(worker) = self.prefetch.as_mut() {
            while let Ok(result) = worker.done.try_recv() {
                worker.pending.remove(&result.key);
                done.push(result);
            }
        }
        for result in done {
            match result.result {
                Ok(texture) => {
                    if self.cache.contains_key(result.key.as_slice()) {
                        // 主路径已抢先同步解码:丢掉重复结果。
                        self.prefetch_dropped += 1;
                        continue;
                    }
                    let bytes = texture.rgba.len();
                    if self.prefetch_budget_bytes == 0 || bytes > self.prefetch_budget_bytes {
                        self.prefetch_dropped += 1;
                        continue;
                    }
                    self.prefetch_clock = self.prefetch_clock.wrapping_add(1);
                    let entry = Prefetched {
                        tex: std::sync::Arc::new(texture),
                        resolved: result.resolved,
                        used: self.prefetch_clock,
                    };
                    if let Some(old) = self.prefetch_pool.insert(result.key, entry) {
                        self.prefetch_bytes = self.prefetch_bytes.saturating_sub(old.tex.rgba.len());
                    }
                    self.prefetch_bytes = self.prefetch_bytes.saturating_add(bytes);
                    self.evict_prefetch();
                }
                // 失败不入池:真正用到时按原路径重新解码并产出诊断,
                // 诊断时刻与内容与未开预取时完全一致。
                Err(_) => self.prefetch_errors += 1,
            }
        }
    }

    /// 预取池按 LRU + 字节预算淘汰。
    fn evict_prefetch(&mut self) {
        while self.prefetch_bytes > self.prefetch_budget_bytes {
            let Some(key) = self
                .prefetch_pool
                .iter()
                .min_by(|(ka, a), (kb, b)| a.used.cmp(&b.used).then_with(|| ka.cmp(kb)))
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.prefetch_pool.remove(&key) {
                self.prefetch_bytes = self.prefetch_bytes.saturating_sub(entry.tex.rgba.len());
                self.prefetch_dropped += 1;
            }
        }
    }

    /// 预取池命中 ⇒ 提升进主缓存(零解码)。`false` = 未命中。
    fn promote_prefetch(&mut self, key: &[u8]) -> bool {
        let Some(entry) = self.prefetch_pool.remove(key) else {
            return false;
        };
        self.prefetch_bytes = self.prefetch_bytes.saturating_sub(entry.tex.rgba.len());
        self.decoded += 1;
        self.prefetch_hits += 1;
        let resolved: CacheKey = std::rc::Rc::from(entry.resolved.as_slice());
        self.insert_cached(
            std::rc::Rc::from(key),
            Cached {
                resolved: Some(resolved),
                result: Ok(entry.tex),
            },
        );
        true
    }

    /// 开关名称编码回退(测试/宿主诊断)。
    pub fn set_name_fallback(&mut self, enabled: bool) {
        self.name_fallback = enabled;
    }

    /// 名称编码回退命中次数。
    #[must_use]
    pub fn name_fallback_hits(&self) -> u64 {
        self.name_fallback_hits
    }

    /// 覆盖缓存预算(字节;0 = 不限制)。测试/宿主诊断用。
    pub fn set_budget_bytes(&mut self, bytes: usize) {
        self.budget_bytes = bytes;
        let live = FxHashSet::default();
        self.enforce_budget(false, &live);
    }

    /// 当前缓存像素字节。
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        self.resident_bytes
    }

    /// 已回收的无引用条目数。
    #[must_use]
    pub fn evicted_count(&self) -> u64 {
        self.evicted
    }

    /// 取走自上次调用以来被预算回收的资产 key。
    ///
    /// # 为什么需要
    ///
    /// 预算是**这里**执行的(CPU 像素),但 GPU 侧另有一份 `asset_ids`
    /// 映射,把 key 永久钉在一张纹理上。两边不同步时,CPU 像素已经按预算
    /// 丢掉、GPU 纹理却一张不释放 ⇒ 显存随「见过的资产种类」单调增长。
    /// 桌面大显存下看不出来,手机上表现为**越玩越卡**(驱动开始换页),
    /// 最终 `Out of Memory`。
    ///
    /// 后端每帧取走这份清单并释放对应 GPU 纹理。被回收的条目保证
    /// `Rc::strong_count == 1`(没有活着的图层引用),所以释放是安全的;
    /// 已经在用的纹理不会出现在这里。
    pub fn take_evicted_keys(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.evicted_keys)
    }

    fn insert_cached(&mut self, key: CacheKey, cached: Cached) {
        self.clock = self.clock.wrapping_add(1);
        let bytes = cached
            .result
            .as_ref()
            .map(|texture| texture.rgba.len())
            .unwrap_or(0);
        let entry = Entry {
            cached,
            bytes,
            used: self.clock,
            inserted: self.clock,
            issue: None,
        };
        if let Some(old) = self.cache.insert(key.clone(), entry) {
            self.resident_bytes = self.resident_bytes.saturating_sub(old.bytes);
            if old.bytes == 0 {
                self.failed_entries = self.failed_entries.saturating_sub(1);
            }
        }
        self.resident_bytes = self.resident_bytes.saturating_add(bytes);
        if bytes == 0 {
            self.failed_entries = self.failed_entries.saturating_add(1);
        }
        self.fresh.insert(key);
        // 不在插入时回收:一次 `preload_parallel` 批量里,后面的 key 会把
        // 同批尚未被图层引用的前序资产当场踢掉(→渲染时重新解码)。
        // 预算在帧边界统一执行(`begin_frame` / `set_budget_bytes`)。
    }

    /// 失败条目只保留最近 `MAX_FAILED_CACHE_ENTRIES` 条,避免坏/缺失
    /// 资产 key 在长会话里无界累积(它们字节为 0,不受像素预算约束)。
    fn enforce_failed_cap(&mut self) {
        if self.failed_entries <= MAX_FAILED_CACHE_ENTRIES {
            return;
        }
        let mut failed: Vec<(CacheKey, u64)> = self
            .cache
            .iter()
            .filter(|(_, entry)| entry.bytes == 0)
            .map(|(key, entry)| (key.clone(), entry.used))
            .collect();
        if failed.len() <= MAX_FAILED_CACHE_ENTRIES {
            return;
        }
        failed.sort_by(|(ka, ua), (kb, ub)| ua.cmp(ub).then_with(|| ka.cmp(kb)));
        let excess = failed.len() - MAX_FAILED_CACHE_ENTRIES;
        for (key, _) in failed.into_iter().take(excess) {
            if self.cache.remove(&key).is_some() {
                self.failed_entries = self.failed_entries.saturating_sub(1);
            }
            self.fresh.remove(&key);
        }
    }

    /// 挑一个可回收条目(`Rc::strong_count == 1` 且不在 live/fresh 集合)。
    fn budget_victim(
        &self,
        skip_fresh: bool,
        live: &FxHashSet<&[u8]>,
    ) -> Option<CacheKey> {
        self.cache
            .iter()
            .filter(|(_, entry)| entry.bytes > 0)
            .filter(|(key, _)| !(skip_fresh && self.fresh.contains(&key[..])))
            .filter(|(key, _)| !live.contains(&key[..]))
            .filter(|(_, entry)| {
                entry
                    .cached
                    .result
                    .as_ref()
                    .ok()
                    .is_some_and(|texture| std::sync::Arc::strong_count(texture) == 1)
            })
            .min_by(|(ka, a), (kb, b)| a.used.cmp(&b.used).then_with(|| ka.cmp(kb)))
            .map(|(key, _)| key.clone())
    }

    /// 超预算时按 LRU 回收**只有缓存引用**的条目(`Rc::strong_count == 1`)。
    /// `live` 是本帧仍被图层/文本引用的资产(硬保护,不回收);
    /// `skip_fresh` = 本帧新插入的条目也跳过(预热/本帧刚解析的资产必须
    /// 活到渲染结束)。实在没有可回收的就保持超预算并留痕。
    fn enforce_budget(&mut self, skip_fresh: bool, live: &FxHashSet<&[u8]>) {
        // 失败条目字节为 0,永远不参与字节预算;单独限条数,避免缺失/坏
        // 资产 key 在长时间游玩里只增不减(每帧探测一次就留一条)。
        self.enforce_failed_cap();
        if self.budget_bytes == 0 {
            return;
        }
        if self.resident_bytes <= self.budget_bytes {
            self.budget_warned = false;
            return;
        }
        while self.resident_bytes > self.budget_bytes {
            let Some(key) = self.budget_victim(skip_fresh, live) else {
                if !self.budget_warned {
                    self.budget_warned = true;
                    log::warn!(
                        target: "yu-render",
                        "[asset] cache over budget ({}B > {}B); live surfaces still reference the remainder",
                        self.resident_bytes,
                        self.budget_bytes
                    );
                }
                break;
            };
            self.fresh.remove(&key);
            if let Some(entry) = self.cache.remove(&key) {
                self.resident_bytes = self.resident_bytes.saturating_sub(entry.bytes);
                if entry.bytes == 0 {
                    self.failed_entries = self.failed_entries.saturating_sub(1);
                }
                self.evicted += 1;
                if self.tuning.asset_timing {
                    log::debug!(
                        target: "yu-render",
                        "[asset] evicted cached asset {} ({}B)",
                        display_bytes(&key),
                        entry.bytes
                    );
                }
                // 通知后端释放这张资产对应的 GPU 纹理(见 `take_evicted_keys`)。
                self.evicted_keys.push(key.to_vec());
            }
        }
    }

    /// 开始新一帧:清空本帧问题清单与解码计时(缓存保留)。
    ///
    /// 缓存预算在这里统一执行:上一帧新插入/被引用的纹理全部豁免,只清掉
    /// 之前帧里已无引用的旧资产;预热批次因此不会被自我驱逐。
    pub fn begin_frame(&mut self) {
        self.begin_frame_inner(None);
    }

    /// 同 [`Self::begin_frame`],但按本帧画面保护仍在场的资产。
    ///
    /// 图层只持有 `TextureRef::Asset(key)` 而不是 `Texture` 的 `Rc`,帧间
    /// `strong_count` 恒为 1;旧实现会把屏幕上的大图误判成"无引用"回收,
    /// 下一帧再解码/上传(角色差分切换的偶发尖峰)。只有真的超预算时才
    /// 构建 live 集合,稳态零额外分配。
    pub fn begin_frame_for(&mut self, frame: &yu_gfx::CompositorFrame) {
        if self.budget_bytes != 0 && self.resident_bytes > self.budget_bytes {
            let live = live_asset_keys(frame);
            self.begin_frame_with_live(&live);
        } else {
            self.begin_frame();
        }
    }

    /// 同 [`Self::begin_frame`],`live` 里的资产不会被预算回收。
    pub fn begin_frame_with_live(&mut self, live: &FxHashSet<&[u8]>) {
        self.begin_frame_inner(Some(live));
    }

    fn begin_frame_inner(&mut self, live: Option<&FxHashSet<&[u8]>>) {
        self.issues.clear();
        self.decode_us = 0;
        self.decode_bytes = 0;
        // 预取结果先进池(不改变缓存的淘汰豁免窗口)。
        self.drain_prefetch();
        if self.budget_bytes != 0 && self.resident_bytes > self.budget_bytes {
            let empty = FxHashSet::default();
            self.enforce_budget(true, live.unwrap_or(&empty));
        } else {
            self.enforce_failed_cap();
            self.budget_warned = false;
        }
        self.fresh.clear();
    }

    /// 解析一个资产 key。成功返回缓存中的纹理;失败返回 `asset.*` [`Diag`]。
    ///
    /// `ensure` 之后只做一次 `get_mut`:同一把借用里推进 LRU 时钟并取纹理
    /// (旧实现 `ensure` + `touch` + `cache.get` 三次哈希查找)。
    pub fn resolve(&mut self, key: &[u8]) -> Result<&Texture, Diag> {
        self.ensure(key)?;
        let entry = Self::touched_entry(&mut self.cache, &mut self.clock, key);
        if entry.cached.result.is_ok() {
            let tex = entry.cached.result.as_ref().expect("checked above");
            return Ok(tex.as_ref());
        }
        let (diag, issue) = Self::failure_issue(entry, key);
        self.issues.insert((key.to_vec(), diag.code.clone()), issue);
        Err(diag)
    }

    /// `TRIM` 的 alpha 包围盒,**从资产自身的 CPU 像素算**并按
    /// `(key, mask)` 缓存。
    ///
    /// # 为什么必须缓存 / 为什么不能读 GPU
    ///
    /// `TRIM` 只裁掉四周全透明的行/列。soft 后端纹理本就在内存,扫一遍即可;
    /// wgpu 后端纹理在显存里,唯一"正统"的读法是 `copy_texture_to_buffer`
    /// —— 移动端 GPU 是 TBDR,那一步等于**把全部 tile 刷回主存并强制管线
    /// 刷新**,真机实测 1100×825 一次 100~291ms(`phases.image=291740us`)。
    ///
    /// 但资产的像素**在解码时就已经在 CPU 上**(`Texture.rgba`),边界是
    /// 资产的固有属性 —— 同一张图反复被 `TRIM` 时结果完全相同。所以在这里
    /// 算一次、按 `key` 缓存,`TRIM` 变成一次查表:零 GPU 往返、零读回。
    ///
    /// 返回 `(x0, y0, x1, y1)`(闭区间);全透明或空图返回 `None`
    /// (与 [`crate::TextComposer`] 无关,纯 alpha 判据)。
    pub fn trim_bounds(&mut self, key: &[u8], mask: i64) -> Option<(u32, u32, u32, u32)> {
        if let Some(hit) = self
            .trim_bounds
            .get(key)
            .and_then(|by_mask| by_mask.get(&mask))
        {
            return *hit;
        }
        let bounds = match self.resolve(key) {
            Ok(tex) => trim_bounds_of(tex, mask),
            Err(_) => None,
        };
        self.trim_bounds
            .entry(key.to_vec())
            .or_default()
            .insert(mask, bounds);
        bounds
    }

    /// `resolve` 的非触摸版本:只判断该 key 当前是否已有 CPU 像素。
    pub fn resident(&self, key: &[u8]) -> bool {
        self.cache
            .get(key)
            .is_some_and(|entry| entry.cached.result.is_ok())
    }

    /// 该 key 是否已有缓存条目(**含失败条目**)。
    ///
    /// 引擎的"本帧资产常驻"扫描用它:失败资产也算"已处理",不能每帧
    /// 重新 preload/探测。
    pub fn cached(&self, key: &[u8]) -> bool {
        self.cache.contains_key(key)
    }

    /// `key` 最近一次内容写入的版本序号。
    ///
    /// 由 [`Self::insert_cached`] 推进;`touch` 的 LRU 更新不改它。GPU 后端
    /// 用它判断同一个 key 的 CPU 侧像素是否被替换(影片帧每帧经
    /// `insert_rgba` 覆盖 `:movie/current`)。
    #[must_use]
    pub fn generation(&self, key: &[u8]) -> Option<u64> {
        self.cache.get(key).map(|entry| entry.inserted)
    }

    /// 解析资产并共享缓存纹理(`Rc` 克隆,O(1))。
    ///
    /// GPU 后端的 CPU 图像加工(`MERGE` 的上层源)用它:旧实现每次解析都把
    /// 整张资产 `rgba.clone()` 到新 `Rc`,一条 2048² 的部件每帧被复制几十次。
    pub fn resolve_shared(&mut self, key: &[u8]) -> Result<std::sync::Arc<Texture>, Diag> {
        self.ensure(key)?;
        let entry = Self::touched_entry(&mut self.cache, &mut self.clock, key);
        if entry.cached.result.is_ok() {
            let tex = entry.cached.result.as_ref().expect("checked above");
            return Ok(std::sync::Arc::clone(tex));
        }
        let (diag, issue) = Self::failure_issue(entry, key);
        self.issues.insert((key.to_vec(), diag.code.clone()), issue);
        Err(diag)
    }

    /// 确保 key 已有缓存条目(成功/失败都会缓存,避免重复探测)。
    fn ensure(&mut self, key: &[u8]) -> Result<(), Diag> {
        if !self.cache.contains_key(key) {
            // 预取池命中:直接采用,免一次同步解码;没赶上就按原路径解码。
            self.drain_prefetch();
            if !self.promote_prefetch(key) {
                let cached = self.load(key);
                self.insert_cached(std::rc::Rc::from(key), cached);
            }
        }
        Ok(())
    }

    /// 取条目并推进 LRU 时钟(在 `ensure` 之后调用;条目必然存在)。
    fn touched_entry<'a>(
        cache: &'a mut FxHashMap<CacheKey, Entry>,
        clock: &mut u64,
        key: &[u8],
    ) -> &'a mut Entry {
        *clock = clock.wrapping_add(1);
        let used = *clock;
        let entry = cache.get_mut(key).expect("cache entry inserted above");
        entry.used = used;
        entry
    }

    /// 失败条目的 `(Diag 副本, 本帧问题摘要)`。
    ///
    /// 摘要首次失败时构造并缓存在条目里(`Rc` 共享),之后每帧只做引用计数;
    /// 旧实现每帧每失败项都克隆 key/code/detail 重建一份。
    fn failure_issue(entry: &mut Entry, key: &[u8]) -> (Diag, std::rc::Rc<AssetIssue>) {
        let diag = match &entry.cached.result {
            Ok(_) => unreachable!("failure_issue 只用于失败条目"),
            Err(diag) => diag.clone(),
        };
        let issue = match &entry.issue {
            Some(issue) => std::rc::Rc::clone(issue),
            None => {
                let issue = std::rc::Rc::new(AssetIssue {
                    key: key.to_vec(),
                    code: diag.code.to_string(),
                    detail: diag.detail.clone(),
                });
                entry.issue = Some(std::rc::Rc::clone(&issue));
                issue
            }
        };
        (diag, issue)
    }

    /// 解析 [`TextureRef`]。`Offscreen/Snapshot/None` 不归本模块物化。
    pub fn resolve_ref(&mut self, texture: &TextureRef) -> Result<&Texture, Diag> {
        match texture {
            TextureRef::Asset(key) => self.resolve(key),
            // `YMV[FRAME]`:按 `(资产, 帧)` 物化(颜色 JPEG + alpha 灰度 JPEG)。
            TextureRef::Movie { asset, frame } => self.resolve_movie(asset, *frame),
            TextureRef::SolidBlack1x1 => Ok(&self.solid),
            TextureRef::Offscreen(id) => Err(unimplemented(
                code::UNSUPPORTED,
                id.as_bytes().to_vec(),
                "离屏纹理由渲染器的 offscreen 表面提供,不经资产管线",
            )),
            TextureRef::Snapshot(id) => Err(unimplemented(
                code::UNSUPPORTED,
                id.0.to_le_bytes().to_vec(),
                "快照纹理:COPY 时序未取证,后端不物化",
            )),
            TextureRef::None => Err(unimplemented(code::UNSUPPORTED, Vec::new(), "图层没有纹理")),
        }
    }

    /// 物化 `YMV` 影片的某一帧(颜色平面 + alpha 平面 → RGBA8)。
    ///
    /// 缓存键是 `(资产, 帧)` 的合成键(以 NUL 开头,不可能与真实资产路径
    /// 冲突),因此同帧的重绘只解码一次。每个资产**只保留最近一帧**(见
    /// [`Self::ensure_movie`]):影片一次只显示一帧,若把 306 帧全留在缓存
    /// 里,一部 400×300 影片会占到 ~147MB 并与普通资产抢 LRU 预算。
    ///
    /// 官方语义(0.495 `0x45934c`):帧号已在 gfx 侧钳位;颜色段解到图层
    /// 表面、`alpha 标志 == 1` 时灰度段作 alpha(`0x4593f4`/`0x459964`)。
    /// 本实现在这里合成一张 RGBA 纹理,后端两类(soft/wgpu)都按普通资产
    /// 消费,不感知影片。
    pub fn resolve_movie(&mut self, asset: &[u8], frame: u32) -> Result<&Texture, Diag> {
        // 合成键只构造一次(旧实现 `movie_frame` 内部再造一次同样的 key)。
        let key = movie_cache_key(asset, frame);
        self.movie_frame_keyed(asset, frame, &key)?;
        let entry = self
            .cache
            .get(key.as_slice())
            .expect("movie frame ensured above");
        Ok(entry
            .cached
            .result
            .as_ref()
            .expect("movie_frame_keyed 只在该帧成功时返回 Ok"))
    }

    /// 同 [`Self::resolve_movie`],返回共享句柄(`Rc` 克隆,O(1))。
    pub fn resolve_movie_shared(
        &mut self,
        asset: &[u8],
        frame: u32,
    ) -> Result<std::sync::Arc<Texture>, Diag> {
        let key = movie_cache_key(asset, frame);
        self.movie_frame_keyed(asset, frame, &key)
    }

    /// 注入一张**由宿主解码**的纹理(键 = 合成资产 key)。
    ///
    /// 用于 `MOVIE` 全屏影片:解码在平台端口之后(pl_mpeg/系统媒体栈),
    /// 像素按帧送进来,渲染端只负责当普通资产采样 —— 与 `LOAD[ID]` 的
    /// 合成资产同一模式。同键重复注入 = 覆盖(帧在变),不新增缓存项。
    ///
    /// 返回被替换的旧纹理缓冲(**仅当没有其它引用时**);影片每帧 8.3MB,
    /// 调用方把它还给解码线程复用,避免每帧分配/释放。
    pub fn insert_rgba(
        &mut self,
        key: &[u8],
        width: u32,
        height: u32,
        mut rgba: Vec<u8>,
    ) -> Option<Vec<u8>> {
        if crate::texture::checked_rgba_len(width, height)
            .map_or(true, |len| rgba.len() != len)
        {
            return Some(rgba);
        }
        let spare = self.take_rgba_vec(key);
        normalize_transparent_alpha_zero(&mut rgba);
        let texture = std::sync::Arc::new(Texture {
            width,
            height,
            rgba,
        });
        // key 只构造一次:Rc 分配后缓存表/`fresh`/`resolved` 共享同一份。
        let key: CacheKey = std::rc::Rc::from(key);
        let cached = Cached {
            resolved: Some(std::rc::Rc::clone(&key)),
            result: Ok(texture),
        };
        self.insert_cached(key, cached);
        spare
    }

    /// 取出同键旧纹理的 RGBA 缓冲(渲染端仍持有时返回 `None`)。
    ///
    /// 只对**唯一引用**的 `Rc<Texture>` 生效;取走后原位放一张 1x1 占位,
    /// 随后 `insert_cached` 会整条替换,占位随即释放。
    fn take_rgba_vec(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        let entry = self.cache.get_mut(key)?;
        let slot = match &mut entry.cached.result {
            Ok(rc) => rc,
            Err(_) => return None,
        };
        let old = std::mem::replace(
            slot,
            std::sync::Arc::new(Texture::solid_black_1x1()),
        );
        match std::sync::Arc::try_unwrap(old) {
            Ok(texture) => Some(texture.rgba),
            Err(old) => {
                *slot = old;
                None
            }
        }
    }

    /// 取影片**常驻容器**(按 `YMV[FILE]` 原字节缓存;缺失/坏容器也缓存)。
    ///
    /// 官方 `0x459094` 在 `YMV[FILE]` 命令内把整份影片读进内存并**解混淆
    /// 全部平面**,之后 `YMV[FRAME]`(`0x45934c`)只在这份缓冲上切段 ⇒
    /// 播放期每帧只有两张 JPEG 解码。若每帧回包重读 + 重做 XOR,6MB 读取
    /// 与 zlib 解压会把 30fps 打穿(`Rc` 共享同一份,克隆 O(1))。
    fn movie_container(&mut self, asset: &[u8]) -> MovieSlot {
        if let Some(hit) = self.movies.get(asset) {
            return hit.clone();
        }
        let mut candidates: Vec<Vec<u8>> = vec![asset.to_vec()];
        let mut with_ext = asset.to_vec();
        with_ext.extend_from_slice(b".ymv");
        candidates.push(with_ext);
        let mut slot = MovieSlot::Missing;
        for candidate in candidates {
            let Ok(lookup) = LookupKey::new(&candidate, self.codec) else {
                continue;
            };
            if !self.source.exists(&lookup) {
                continue;
            }
            let Ok(bytes) = self.source.open(&lookup) else {
                continue;
            };
            slot = match yu_format::ymv::DecryptedYmv::parse(&bytes, &candidate) {
                Ok(container) => MovieSlot::Ready {
                    path: candidate,
                    container: std::rc::Rc::new(container),
                },
                Err(diag) => MovieSlot::Broken {
                    path: candidate,
                    code: diag.code.to_string(),
                    detail: diag.detail.clone(),
                },
            };
            break;
        }
        self.movies.insert(asset.to_vec(), slot.clone());
        slot
    }

    /// 物化影片帧并返回共享句柄(两个 `resolve_movie*` 的共同实现)。
    ///
    /// `key` 由调用方按 `(资产, 帧)` 预先构造(只算一次);换到新帧时把该
    /// 资产的**上一帧**从缓存摘掉(已交给图层/快照的 `Rc` 不受影响,只是
    /// 不再命中);失败的帧同样缓存,避免每帧重探。
    fn movie_frame_keyed(
        &mut self,
        asset: &[u8],
        frame: u32,
        key: &[u8],
    ) -> Result<std::sync::Arc<Texture>, Diag> {
        if !self.cache.contains_key(key) {
            let cached = self.load_movie(asset, frame);
            self.insert_cached(std::rc::Rc::from(key), cached);
            if let Some(previous) = self.movie_keeper.insert(asset.to_vec(), frame) {
                if previous != frame {
                    let stale = movie_cache_key(asset, previous);
                    if let Some(entry) = self.cache.remove(stale.as_slice()) {
                        self.resident_bytes = self.resident_bytes.saturating_sub(entry.bytes);
                        if entry.bytes == 0 {
                            self.failed_entries = self.failed_entries.saturating_sub(1);
                        }
                    }
                    self.fresh.remove(stale.as_slice());
                }
            }
        }
        let entry = Self::touched_entry(&mut self.cache, &mut self.clock, key);
        if entry.cached.result.is_ok() {
            let tex = entry.cached.result.as_ref().expect("checked above");
            return Ok(std::sync::Arc::clone(tex));
        }
        // 问题清单按**资产** key 记(合成键对使用者无意义)。
        let (diag, issue) = Self::failure_issue(entry, asset);
        self.issues.insert((asset.to_vec(), diag.code.clone()), issue);
        Err(diag)
    }

    /// 本帧已记录的资产问题(按 `(key, code)` 升序)。
    pub fn issues(&self) -> Vec<AssetIssue> {
        let mut out: Vec<AssetIssue> = self
            .issues
            .values()
            .map(|issue| (**issue).clone())
            .collect();
        // FxHashMap 无序遍历;诊断输出保持稳定的 key/code/detail 顺序。
        out.sort_by(|a, b| {
            a.key
                .cmp(&b.key)
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.detail.cmp(&b.detail))
        });
        out
    }

    /// 已成功解码的纹理数(缓存未命中且解码成功时 +1)。
    pub fn decoded_count(&self) -> u64 {
        self.decoded
    }

    /// 当前缓存条目数。
    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// 某 key 命中的实际路径(未解析/缺失时 `None`)。
    pub fn resolved_path(&self, key: &[u8]) -> Option<&[u8]> {
        self.cache
            .get(key)
            .and_then(|entry| entry.cached.resolved.as_deref())
    }

    /// 解码并记账(VFS 读 + 图像解码;仅缓存未命中时调用)。
    fn load(&mut self, key: &[u8]) -> Cached {
        let started = std::time::Instant::now();
        let cached = self.load_inner(key);
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.decode_us = self.decode_us.saturating_add(elapsed_us);
        if let Ok(texture) = &cached.result {
            self.decode_bytes = self.decode_bytes.saturating_add(texture.rgba.len() as u64);
            if self.tuning.asset_timing {
                log::warn!(
                    target: "yu-render",
                    "[asset] key={} size={}x{} bytes={} decode={}us",
                    display_bytes(key),
                    texture.width,
                    texture.height,
                    texture.rgba.len(),
                    elapsed_us
                );
            }
        }
        cached
    }

    /// 编码不一致时的**唯一同名**回退:脚本 key 按本工程 codec 解码,
    /// 目录内候选按本 codec 与另一 codec 各试一次;两边 Unicode 全名相等
    /// (含扩展名)且只有一个候选时返回其真实字节路径,否则 `None`。
    ///
    /// 只用于原始字节 miss 之后;原始命中永远优先。歧义(两个不同字节名
    /// 指向同一 Unicode)不猜,保持 `asset.missing`。
    fn name_encoding_fallback(&self, candidate: &[u8]) -> Option<Vec<u8>> {
        if candidate.iter().all(|b| *b < 0x80) {
            return None;
        }
        // 候选编码 = 本作声明的编码 + 其余已知编码(CP932/GBK/Big5)。
        // 汉化补丁可能把文件名按另一种码页重新打包,这里要把它们都试一遍;
        // 用 `Codec::ALL` 而不是写死两个分支,新增码页不必回来改这里。
        let script = self.codec;
        let (dir, name) = split_dir_name(candidate, self.codec);
        let want = script.decode(name, name).ok()?;
        let dir_key = LookupKey::new(dir, self.codec).ok()?;
        let entries = self.source.list(&dir_key).ok()?;
        let mut hit: Option<Vec<u8>> = None;
        for entry in entries {
            if entry.kind != EntryKind::File || entry.name == name {
                continue;
            }
            let matched = yu_format::Codec::ALL.iter().any(|codec| {
                codec
                    .decode(&entry.name, &entry.name)
                    .ok()
                    .is_some_and(|text| text.eq_ignore_ascii_case(&want))
            });
            if matched {
                if hit.is_some() {
                    return None; // 歧义:宁可 miss 也不猜
                }
                hit = Some(entry.name.clone());
            }
        }
        let entry = hit?;
        let mut full = dir.to_vec();
        full.extend_from_slice(&entry);
        Some(full)
    }

    /// 诊断:同目录里是否存在**同一 Unicode 名、不同字节编码**的条目。
    ///
    /// 只拼进 `asset.missing` 的 detail,不改变查找结果。脚本字面量是
    /// CP932;若 YPF/散盘在非日语区打包,文件名会按主机 ACP(GBK)落盘,
    /// 两边 Unicode 相同、字节不同 —— 本地重打包/汉化后资源“消失”的
    /// 典型形态。官方查找按原始字节哈希,同样不会命中。
    fn encoding_mismatch_hint(&self, key: &[u8]) -> Option<String> {
        if key.iter().all(|b| *b < 0x80) {
            return None;
        }
        let script = self.codec;
        let key_text = script.decode(key, key).ok()?;
        let (dir, name) = split_dir_name(key, self.codec);
        let name_text = script.decode(name, name).ok()?;
        let name_stem = strip_image_extension(&name_text);
        let dir_key = LookupKey::new(dir, self.codec).ok()?;
        let entries = self.source.list(&dir_key).ok()?;
        for entry in entries {
            if entry.kind != EntryKind::File || entry.name == name {
                continue;
            }
            for codec in yu_format::Codec::ALL {
                let Ok(text) = codec.decode(&entry.name, &entry.name) else {
                    continue;
                };
                if strip_image_extension(&text).eq_ignore_ascii_case(name_stem) {
                    return Some(format!(
                        ";同名条目存在但编码不同: 脚本 {} `{}` ↔ 数据源 {} `{}`",
                        script.as_str(),
                        key_text,
                        codec.as_str(),
                        text
                    ));
                }
            }
        }
        None
    }

    /// 读包内字节（不做图像解码）。返回 `(命中候选, 原始字节)`；失败时
    /// 返回可直接入缓存的 `Cached`（与 `load_inner` 同诊断）。
    fn read_source(&mut self, key: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Cached> {
        let candidates = self.candidates(key);
        for (candidate, format) in candidates {
            let mut lookup = match LookupKey::new(&candidate, self.codec) {
                Ok(lookup) => lookup,
                Err(diag) => {
                    return Err(Cached {
                        resolved: None,
                        result: Err(unimplemented(
                            code::MISSING,
                            key.to_vec(),
                            format!(
                                "候选路径无法归一: {} ({})",
                                display_bytes(&candidate),
                                diag.detail
                            ),
                        )),
                    });
                }
            };
            let mut resolved = candidate.clone();
            if !self.source.exists(&lookup) {
                if !self.name_fallback {
                    continue;
                }
                let Some(actual) = self.name_encoding_fallback(&candidate) else {
                    continue;
                };
                let Ok(actual_key) = LookupKey::new(&actual, self.codec) else {
                    continue;
                };
                if !self.source.exists(&actual_key) {
                    continue;
                }
                log::info!(
                    target: "yu-render",
                    "[asset] name-encoding fallback: {} -> {}",
                    display_bytes(&candidate),
                    display_bytes(&actual)
                );
                self.name_fallback_hits = self.name_fallback_hits.saturating_add(1);
                resolved = actual;
                lookup = actual_key;
            }
            if let Some(format) = format {
                if format == ImageFormat::Psb || matches!(format, ImageFormat::Other(_)) {
                    return Err(Cached {
                        resolved: Some(std::rc::Rc::from(resolved.as_slice())),
                        result: Err(unimplemented(
                            code::UNSUPPORTED,
                            key.to_vec(),
                            format!(
                                "命中 {}:引擎格式码 {} 没有解码器",
                                display_bytes(&resolved),
                                format.as_str()
                            ),
                        )),
                    });
                }
            }
            let bytes = match self.source.open(&lookup) {
                Ok(bytes) => bytes,
                Err(diag) => {
                    return Err(Cached {
                        resolved: Some(std::rc::Rc::from(resolved.as_slice())),
                        result: Err(Diag::recoverable(code::MISSING, Boundary::Data)
                            .at_data(resolved.clone(), 0)
                            .with_detail(format!(
                                "命中 {} 但读取失败: {}",
                                display_bytes(&resolved),
                                diag.detail
                            ))),
                    });
                }
            };
            return Ok((resolved, bytes));
        }
        let tried = self.candidates(key).len();
        let hint = self.encoding_mismatch_hint(key).unwrap_or_default();
        Err(Cached {
            resolved: None,
            result: Err(Diag::recoverable(code::MISSING, Boundary::Data)
                .at_data(key.to_vec(), 0)
                .with_detail(format!(
                    "资产 {} 不存在;已尝试 {tried} 个候选{hint}",
                    display_bytes(key)
                ))),
        })
    }

    fn load_inner(&mut self, key: &[u8]) -> Cached {
        let (candidate, bytes) = match self.read_source(key) {
            Ok(value) => value,
            Err(cached) => return cached,
        };
        let decoded = decode_asset_cached(&bytes, self.tuning);
        match decoded {
            Ok(texture) => {
                self.decoded += 1;
                Cached {
                    resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                    result: Ok(std::sync::Arc::new(texture)),
                }
            }
            Err(err) => Cached {
                resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                result: Err(Diag::recoverable(code::DECODE, Boundary::Data)
                    .at_data(candidate.clone(), 0)
                    .with_detail(format!(
                        "命中 {} 但解码失败: {err}",
                        display_bytes(&candidate)
                    ))),
            },
        }
    }

    /// 解码 `YMV` 影片的一帧(失败也计时/记字节,口径与 [`Self::load`] 一致)。
    fn load_movie(&mut self, asset: &[u8], frame: u32) -> Cached {
        let started = std::time::Instant::now();
        let cached = self.load_movie_inner(asset, frame);
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.decode_us = self.decode_us.saturating_add(elapsed_us);
        if let Ok(texture) = &cached.result {
            self.decode_bytes = self.decode_bytes.saturating_add(texture.rgba.len() as u64);
            if self.tuning.asset_timing {
                log::warn!(
                    target: "yu-render",
                    "[movie] asset={} frame={} size={}x{} bytes={} decode={}us",
                    display_bytes(asset),
                    frame,
                    texture.width,
                    texture.height,
                    texture.rgba.len(),
                    elapsed_us
                );
            }
        }
        cached
    }

    /// 读影片资产 → 解析容器 → 解该帧两段 JPEG → 合成 RGBA8。
    ///
    /// 候选序:`YMV[FILE]` 原字节 → `原字节 + ".ymv"`(语料两种写法都有;
    /// 见 `yu-rt` 的 `resolve_movie_meta`,两处必须同口径,否则会出现
    /// 「VM 量到元数据、渲染端却找不到资产」)。
    ///
    /// **容器字节按资产缓存**(见 [`Self::movie_bytes`]):官方 `0x459094`
    /// 在 `YMV[FILE]` 时把整份影片读进内存,之后换帧只在该缓冲上切段
    /// (`0x45934c`);若每帧回包重读,单是 6MB 读取+解压就能把 30fps 打穿
    /// (实测掉到 30fps、render 1.35ms→10ms)。
    fn load_movie_inner(&mut self, asset: &[u8], frame: u32) -> Cached {
        let container = match self.movie_container(asset) {
            MovieSlot::Missing => {
                return Cached {
                    resolved: None,
                    result: Err(unimplemented(
                        code::MISSING,
                        asset.to_vec(),
                        format!("影片资产不存在: {}", display_bytes(asset)),
                    )),
                };
            }
            MovieSlot::Broken {
                path,
                code,
                detail,
            } => {
                return Cached {
                    resolved: Some(std::rc::Rc::from(path.as_slice())),
                    result: Err(Diag::recoverable(code::MOVIE, Boundary::Data)
                        .at_data(asset.to_vec(), 0)
                        .with_detail(format!("{code}: {detail}"))),
                };
            }
            MovieSlot::Ready { path, container } => (path, container),
        };
        let (candidate, container) = container;
        let ymv = &container;
        let info = ymv.info();
        if frame >= info.frames {
            return Cached {
                resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                result: Err(Diag::recoverable(code::MOVIE, Boundary::Data)
                    .at_data(asset.to_vec(), 0)
                    .with_detail(format!(
                        "帧号 {frame} 越界(影片共 {} 帧;gfx 侧应已钳位)",
                        info.frames
                    ))),
            };
        }
        let Some((color_jpeg, alpha_jpeg)) = ymv.frame_planes(frame) else {
            return Cached {
                resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                result: Err(Diag::recoverable(code::MOVIE, Boundary::Data)
                    .at_data(asset.to_vec(), 0)
                    .with_detail(format!("第 {frame} 帧段区间不可读"))),
            };
        };
        let color = match image::load_from_memory(color_jpeg) {
            Ok(img) => img.to_rgb8(),
            Err(err) => {
                return Cached {
                    resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                    result: Err(Diag::recoverable(code::DECODE, Boundary::Data)
                        .at_data(asset.to_vec(), 0)
                        .with_detail(format!("颜色平面 JPEG 解码失败(帧 {frame}): {err}"))),
                };
            }
        };
        let (width, height) = (color.width(), color.height());
        if width == 0 || height == 0 {
            return Cached {
                resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                result: Err(Diag::recoverable(code::DECODE, Boundary::Data)
                    .at_data(asset.to_vec(), 0)
                    .with_detail(format!("颜色平面尺寸为 0(帧 {frame})"))),
            };
        }
        // alpha 平面:只有 `标志 == 1` 且段存在时才合成;尺寸不一致时按
        // 「无 alpha」处理(畸形容器不猜,记诊断)。
        let mut alpha_note = None;
        let alpha = alpha_jpeg.and_then(|jpeg| match image::load_from_memory(jpeg) {
            Ok(img) => {
                let luma = img.to_luma8();
                if luma.width() == width && luma.height() == height {
                    Some(luma.into_raw())
                } else {
                    alpha_note = Some(format!(
                        "alpha 平面 {}x{} 与颜色平面 {}x{} 不一致;按不透明处理",
                        luma.width(),
                        luma.height(),
                        width,
                        height
                    ));
                    None
                }
            }
            Err(err) => {
                alpha_note = Some(format!("alpha 平面 JPEG 解码失败: {err};按不透明处理"));
                None
            }
        });
        let mut rgba = Vec::with_capacity(color.as_raw().len() / 3 * 4);
        let rgb = color.as_raw();
        for (i, px) in rgb.chunks_exact(3).enumerate() {
            rgba.extend_from_slice(px);
            rgba.push(alpha.as_ref().map_or(255, |a| a[i]));
        }
        normalize_transparent_alpha_zero(&mut rgba);
        if let Some(note) = alpha_note {
            log::warn!(
                target: "yu-render",
                "[movie] {} 帧 {}:{}",
                display_bytes(asset),
                frame,
                note
            );
        }
        self.decoded += 1;
        Cached {
            resolved: Some(std::rc::Rc::from(candidate.as_slice())),
            result: Ok(std::sync::Arc::new(Texture {
                width,
                height,
                rgba,
            })),
        }
    }

    /// 并行预热一批尚未缓存的资产：顺序读包 + 多线程图像解码，最后按输入
    /// 顺序写回缓存。互不依赖的资产解码可并行；帧边界/插入顺序不变。
    ///
    /// 官方 `CG[FILE]` 在命令处理体内同步装载；这里只缩小同一命令批次的
    /// 墙钟，不改变“命令所在帧完成”的语义。
    pub fn preload_parallel(&mut self, keys: &[Vec<u8>]) {
        // 后台已经解好的资产直接采用;其余仍按原路径并行解码。
        self.drain_prefetch();
        for key in keys {
            if !self.cache.contains_key(key.as_slice()) {
                self.promote_prefetch(key);
            }
        }
        let mut jobs = Vec::new();
        let mut seen = FxHashSet::default();
        let read_started = std::time::Instant::now();
        let mut read_bytes = 0usize;
        for key in keys {
            if self.cache.contains_key(key.as_slice()) || !seen.insert(key.as_slice()) {
                continue;
            }
            match self.read_source(key) {
                Ok((candidate, bytes)) => {
                    read_bytes = read_bytes.saturating_add(bytes.len());
                    jobs.push((key.clone(), candidate, bytes));
                }
                Err(cached) => {
                    self.insert_cached(std::rc::Rc::from(key.as_slice()), cached);
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        let read_us = u64::try_from(read_started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let started = std::time::Instant::now();
        let tuning = self.tuning;
        // 只有一张图(最常见的差分切换)时**不建线程**:`scope` + spawn + join
        // 本身约 0.1ms,比解码小图还贵;单线程路径的像素与并行完全一致。
        if jobs.len() == 1 {
            let (_, _, bytes) = &jobs[0];
            let result = std::panic::catch_unwind(|| decode_asset_cached(bytes, tuning))
                .unwrap_or_else(|_| Err("PNG 解码线程 panic".to_string()));
            let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            self.decode_us = self.decode_us.saturating_add(elapsed_us);
            if tuning.asset_timing {
                log::warn!(
                    target: "yu-render",
                    "[asset] preload keys=1 read={}us decode={}us bytes={}",
                    read_us,
                    elapsed_us,
                    read_bytes
                );
            }
            self.store_preload_result(0, result, &jobs);
            return;
        }
        // 官方线程只有软件合成池 + 影片播放(REA 0.495 `0x463f50` / `0x422268`),
        // 资源解码是命令内单线程;这里的并行是登记分歧(DIV-GFX-067)。
        // 留一核给主线程/音频,上限 4;结果按输入序写回,像素与串行一致。
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1))
            .unwrap_or(3)
            .clamp(1, 4)
            .min(jobs.len());
        let chunk = jobs.len().div_ceil(workers);
        let decoded: Vec<(usize, Result<Texture, String>)> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (base, part) in jobs.chunks(chunk).enumerate() {
                handles.push(scope.spawn(move || {
                    part.iter()
                        .enumerate()
                        .map(|(offset, (_, _, bytes))| {
                            let result = std::panic::catch_unwind(|| decode_asset_cached(bytes, tuning))
                                .unwrap_or_else(|_| Err("PNG 解码线程 panic".to_string()));
                            (base * chunk + offset, result)
                        })
                        .collect::<Vec<_>>()
                }));
            }
            handles
                .into_iter()
                .flat_map(|handle| match handle.join() {
                    Ok(rows) => rows,
                    Err(_) => {
                        log::error!(
                            target: "yu-render",
                            "[asset] preload worker panic; affected assets fall back to lazy decode"
                        );
                        Vec::new()
                    }
                })
                .collect()
        });
        let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.decode_us = self.decode_us.saturating_add(elapsed_us);
        if tuning.asset_timing {
            log::warn!(
                target: "yu-render",
                "[asset] preload keys={} read={}us decode={}us bytes={}",
                jobs.len(),
                read_us,
                elapsed_us,
                read_bytes
            );
        }
        for (index, result) in decoded {
            self.store_preload_result(index, result, &jobs);
        }
    }

    /// 把一张预解码结果写回缓存(与 `preload_parallel` 的成功/失败口径一致)。
    fn store_preload_result(
        &mut self,
        index: usize,
        result: Result<Texture, String>,
        jobs: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
    ) {
        let (key, candidate, _) = &jobs[index];
        let cached = match result {
            Ok(texture) => {
                self.decoded += 1;
                self.decode_bytes = self.decode_bytes.saturating_add(texture.rgba.len() as u64);
                Cached {
                    resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                    result: Ok(std::sync::Arc::new(texture)),
                }
            }
            Err(err) => Cached {
                resolved: Some(std::rc::Rc::from(candidate.as_slice())),
                result: Err(Diag::recoverable(code::DECODE, Boundary::Data)
                    .at_data(candidate.clone(), 0)
                    .with_detail(format!(
                        "命中 {} 但解码失败: {err}",
                        display_bytes(candidate)
                    ))),
            },
        };
        self.insert_cached(std::rc::Rc::from(key.as_slice()), cached);
    }

    fn candidates(&self, key: &[u8]) -> Vec<(Vec<u8>, Option<ImageFormat>)> {
        let mut out = Vec::new();
        if has_extension(key, self.codec) {
            out.push((key.to_vec(), known_extension_format(key)));
        }
        for format in &self.probe_order {
            let Some(ext) = format.extension() else {
                continue;
            };
            let mut candidate = key.to_vec();
            candidate.extend_from_slice(ext.as_bytes());
            out.push((candidate, Some(*format)));
        }
        // `.webp` 是**通用扩展名能力**:官方 `yscfg` 码表因版本而异,
        // 不能把 webp 塞进任何一版码表;这里在码表之后追加一次探测。
        if !has_extension(key, self.codec)
            && !self
                .probe_order
                .iter()
                .any(|f| f.extension() == Some(".webp"))
        {
            let mut candidate = key.to_vec();
            candidate.extend_from_slice(b".webp");
            out.push((candidate, Some(ImageFormat::Webp)));
        }
        if out.is_empty() {
            out.push((key.to_vec(), None));
        }
        out
    }
}

/// 本帧仍会被绘制/当源/当文本图像使用的资产 key。
///
/// 缓存预算回收的**硬保护集合**(只在超预算时构建)。见
/// [`TextureStore::begin_frame_for`]。
fn live_asset_keys(frame: &yu_gfx::CompositorFrame) -> FxHashSet<&[u8]> {
    use yu_gfx::Op;

    fn add_texture<'a>(
        out: &mut FxHashSet<&'a [u8]>,
        texture: &'a TextureRef,
    ) {
        if let TextureRef::Asset(key) = texture {
            out.insert(key.as_slice());
        }
    }

    let mut out = FxHashSet::default();
    for layer in &frame.layers {
        add_texture(&mut out, &layer.texture);
    }
    for pass in &frame.passes {
        // 纹理 pass 的 copy/image 源可能属于已被 `CGEND` 删除的层
        // (`source_texture` 是命令时刻的冻结引用),也要保护。
        for op in &pass.ops {
            match op {
                Op::Layer(layer) => add_texture(&mut out, &layer.texture),
                Op::Group(group) => add_texture(&mut out, &group.layer.texture),
                Op::Transition(transition) => {
                    add_texture(&mut out, &transition.from);
                    if let Some(to) = &transition.to {
                        add_texture(&mut out, to);
                    }
                }
            }
        }
    }
    out
}

fn unimplemented(code: &'static str, path: Vec<u8>, detail: impl Into<String>) -> Diag {
    Diag::new(code, Severity::Unimplemented, Boundary::Data)
        .at_data(path, 0)
        .with_detail(detail)
}

use yu_format::image_ext::{
    ends_with_ascii_ci, has_extension, last_component, strip_image_extension,
};

/// 按编解码器把路径劈成 `(父目录含尾部分隔符, 文件名)`。
fn split_dir_name(key: &[u8], codec: Codec) -> (&[u8], &[u8]) {
    let name = last_component(key, codec);
    let dir_len = key.len() - name.len();
    (&key[..dir_len], name)
}

fn known_extension_format(key: &[u8]) -> Option<ImageFormat> {
    if ends_with_ascii_ci(key, b".png") {
        Some(ImageFormat::Png)
    } else if ends_with_ascii_ci(key, b".bmp") {
        Some(ImageFormat::Bmp)
    } else if ends_with_ascii_ci(key, b".jpg") || ends_with_ascii_ci(key, b".jpeg") {
        Some(ImageFormat::Jpg)
    } else if ends_with_ascii_ci(key, b".gif") {
        Some(ImageFormat::Gif)
    } else if ends_with_ascii_ci(key, b".psb") {
        Some(ImageFormat::Psb)
    } else if ends_with_ascii_ci(key, b".ydg") {
        // 0.500 商业分支的 UI 容器(`YDG` + QOI 帧)。
        Some(ImageFormat::Ydg)
    } else if ends_with_ascii_ci(key, b".jxl") {
        Some(ImageFormat::Jxl)
    } else if ends_with_ascii_ci(key, b".qoi") {
        Some(ImageFormat::Qoi)
    } else if ends_with_ascii_ci(key, b".avif") {
        Some(ImageFormat::Avif)
    } else if ends_with_ascii_ci(key, b".webp") {
        // v555 商业包主力格式(`image` 的 webp feature 解码)。
        Some(ImageFormat::Webp)
    } else {
        None
    }
}

/// 按平台选择 PNG 解码实现。
///
/// # 为什么分平台
///
/// libpng 1.6 的 SIMD 反滤波**只有 ARM NEON / MIPS / PowerPC 实现,x86 一片空白**
/// (`vendor/` 下只有 `arm/`、`mips/`、`powerpc/`)。它的标量 Paeth 带两个数据
/// 相关分支(`pngrutil.c` 的 `if (pb<pa)` / `if (pc<pa)`),在 x86 上无法被编译器
/// 向量化;实测同一张 1100×825 RGBA PNG:x86 上 libpng 7627µs vs `image` 1897µs
/// (**慢 4 倍**)。
///
/// 而 arm64 上 `libpng-sys` 会编译 `arm/filter_neon_intrinsics.c`,运行期由
/// `png_init_filter_functions_neon` 把 `png_read_filter_row_{up,sub4,avg4,
/// paeth4}_neon` 挂到函数指针上 —— 差分图(RGBA, bpp=4)走的正是 `avg4`/`paeth4`。
///
/// 因此:
/// - **Android/arm64**:libpng + NEON(CPU 侧确有提升的可能);
/// - **其它平台**:保持 `image` crate(它用 stb 的 branch-free Paeth,x86 上更快)。
///
/// 两条路径的输出逐字节相同(`png_libpng_parity` 用例对 1253 张语料做过对拍),
/// 所以分平台只影响性能,不影响像素。
/// 解码进资产缓存:在原始解码结果上原地执行一次官方 `CG[FILE]`
/// 透明灰归一化,缓存与层表面共用同一份像素。
fn decode_asset_cached(bytes: &[u8], tuning: RenderTuning) -> Result<Texture, String> {
    let mut texture = decode_asset(bytes, tuning)?;
    normalize_transparent_alpha_zero(&mut texture.rgba);
    Ok(texture)
}

fn decode_asset(bytes: &[u8], _tuning: RenderTuning) -> Result<Texture, String> {
    // 官方 0.495 所有表面/图像解码器上限：宽高 <= 0x2000（8192）。
    // 在解码前先按文件头拒绝超限尺寸，避免 image crate 按畸形 IHDR/SOF
    // 提前分配巨量缓冲。
    if let Some((w, h)) = yu_format::image_header::dimensions(bytes) {
        if w == 0
            || h == 0
            || w > crate::texture::MAX_SURFACE_DIM
            || h > crate::texture::MAX_SURFACE_DIM
        {
            return Err(format!(
                "图像尺寸 {w}x{h} 无效或超过官方上限 {}x{}",
                crate::texture::MAX_SURFACE_DIM,
                crate::texture::MAX_SURFACE_DIM
            ));
        }
    }
    // YCG：4.7x 商业包把 `.png` 条目存成 YCG 容器（不是 PNG 字节）。
    // 缺这一层会让所有 47x/48x 包里的 CG/UI 解码失败 → 整屏黑。
    // 容器布局/字段证据见 `yu_format::ycg` 模块文档(官方 0.479
    // `FUN_004254e4` @0x4254e4 + `FUN_0048384c` zlib 包装)。
    if yu_format::ycg::is_ycg(bytes) {
        let image = yu_format::ycg::decode(bytes)
            .map_err(|diag| format!("{}: {}", diag.code, diag.detail))?;
        return Ok(Texture {
            width: image.width,
            height: image.height,
            rgba: image.rgba,
        });
    }
    // YDG：0.500 商业分支的 UI 主力格式(`cgsys/**` 全是 `.ydg`)。
    // 容器里的“帧”是**按行切分的瓦片**(每片同宽、高度累加 = 画布高;
    // 例:1920×1080 背景 = 4×1920×270),不是动画帧。官方 `FUN_00449a08`
    // 把每片解码进同一个 `width × total_height` 缓冲的 y 偏移处;这里
    // 按同一语义拼回整图。编码 0=QOI / 2=WebP。
    if yu_format::ydg::is_ydg(bytes) {
        let ydg = yu_format::ydg::parse(bytes)
            .map_err(|diag| format!("{}: {}", diag.code, diag.detail))?;
        let width = u32::from(ydg.width);
        let height = u32::from(ydg.height);
        let mut rgba = crate::texture::alloc_texture(width, height, [0, 0, 0, 0])
            .map_err(|diag| format!("{}: {}", diag.code, diag.detail))?
            .rgba;
        let mut y = 0u32;
        for (index, frame) in ydg.frames.iter().enumerate() {
            // 官方 `FUN_00449a08` 把每片直接解码进同一张
            // `width × total_height` 缓冲的 y 偏移处;QOI 瓦片直接写最终
            // 画布,不再产生逐片 `QoiImage`/临时 Texture 与整片拷贝。
            let copy_h = u32::from(frame.height);
            let dst_start = (y * width * 4) as usize;
            let dst_end = dst_start + (copy_h * width * 4) as usize;
            let dst = &mut rgba[dst_start..dst_end];
            match frame.codec {
                yu_format::ydg::YdgCodec::Qoi => {
                    yu_format::ydg::decode_qoi_into(frame.bytes, (ydg.width, frame.height), dst)
                        .map_err(|diag| format!("{}: {}", diag.code, diag.detail))?;
                }
                // WebP 帧交给宿主解码器(与 `.webp` 资产同一路径)。
                yu_format::ydg::YdgCodec::WebP => {
                    let piece = decode_with_image(frame.bytes)
                        .map_err(|e| format!("YDG 帧 {index} WebP: {e}"))?;
                    if piece.width != width || piece.height != copy_h {
                        return Err(format!(
                            "YDG 帧 {index} 尺寸 {}x{} 与帧表 {}x{} 不一致",
                            piece.width, piece.height, width, frame.height
                        ));
                    }
                    dst.copy_from_slice(&piece.rgba[..(copy_h * width * 4) as usize]);
                }
                yu_format::ydg::YdgCodec::Other(code) => {
                    return Err(format!("YDG 帧编码 {code} 未接入解码器"));
                }
            }
            y += copy_h;
        }
        return Ok(Texture {
            width,
            height,
            rgba,
        });
    }
    // 独立 `.qoi`(0.500 扩展码 8;无 YDG 容器)复用同一 QOI 解码器。
    if bytes.len() >= 14 && bytes.starts_with(b"qoif") {
        let w = u16::try_from(u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]))
            .map_err(|_| "QOI 宽超出 u16".to_string())?;
        let h = u16::try_from(u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]))
            .map_err(|_| "QOI 高超出 u16".to_string())?;
        let image = yu_format::ydg::decode_qoi(bytes, (w, h))
            .map_err(|diag| format!("{}: {}", diag.code, diag.detail))?;
        return Ok(Texture {
            width: image.width,
            height: image.height,
            rgba: image.rgba,
        });
    }
    // 32bpp BI_RGB BMP:官方手册 `cg/cg.html` 明确「BMP は 32bitBMP
    // (24bit画像＋α画像)に対応」。`image` crate 对 BI_RGB 32bpp 走
    // `RGB32`(第 4 字节不参与解码,输出 alpha=255),会把带白底/透明洞的
    // 老 UI 资产画成实心。这里在通用解码前补一条 BGRA 路径:
    // - 任意 alpha 字节非 0 ⇒ 按真实 alpha;
    // - 全 0 ⇒ 旧式"第 4 字节未使用"资产,回退不透明(避免整层消失)。
    if let Some(result) = decode_bmp32_bgra(bytes) {
        return result;
    }
    #[cfg(target_os = "android")]
    if is_png(bytes) && _tuning.png_backend == PngBackend::Libpng {
        // 后端选择来自宿主参数(`EngineOptions.tuning.png_backend`;Android
        // 壳经 `RunConfig.png_backend` 给值),不再读环境变量。
        let started = std::time::Instant::now();
        let fast = crate::png_libpng::decode_texture(bytes);
        let fast_us = started.elapsed().as_micros();
        // 对比模式:同一份 PNG 两条路径都解,验证像素一致并给出倍率。
        if _tuning.png_cmp {
            let t2 = std::time::Instant::now();
            let slow = decode_with_image(bytes);
            let slow_us = t2.elapsed().as_micros();
            match (&fast, &slow) {
                (Ok(a), Ok(b)) => log::warn!(
                    target: "yu-kernel",
                    "[pngcmp] {}x{} libpng={}us image={}us ratio={:.2}x same={}",
                    a.width,
                    a.height,
                    fast_us,
                    slow_us,
                    slow_us as f64 / fast_us.max(1) as f64,
                    a.width == b.width && a.height == b.height && a.rgba == b.rgba
                ),
                _ => log::warn!(
                    target: "yu-kernel",
                    "[pngcmp] libpng={}us(ok={}) image={}us(ok={})",
                    fast_us,
                    fast.is_ok(),
                    slow_us,
                    slow.is_ok()
                ),
            }
        }
        return fast.or_else(|_| decode_with_image(bytes));
    }
    decode_with_image(bytes)
}
/// 32bpp BI_RGB BMP → RGBA。返回 `None` = 不是该格式,交给后续解码器。
///
/// 只接管 `compression == 0` 的 32bpp;`BI_BITFIELDS` 仍由 `image` 处理。
fn decode_bmp32_bgra(bytes: &[u8]) -> Option<Result<Texture, String>> {
    if bytes.len() < 54 || &bytes[0..2] != b"BM" {
        return None;
    }
    let u16_at = |off: usize| u16::from_le_bytes([bytes[off], bytes[off + 1]]);
    let u32_at = |off: usize| {
        u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
    };
    let i32_at = |off: usize| {
        i32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
    };
    let data_off = u32_at(10) as usize;
    let dib = u32_at(14);
    if dib < 40 {
        return None;
    }
    let width = i32_at(18);
    let height = i32_at(22);
    let bpp = u16_at(28);
    let compression = u32_at(30);
    if width <= 0 || height == 0 || bpp != 32 || compression != 0 {
        return None;
    }
    let w = width as usize;
    let h = height.unsigned_abs() as usize;
    if w > crate::texture::MAX_SURFACE_DIM as usize
        || h > crate::texture::MAX_SURFACE_DIM as usize
    {
        return Some(Err(format!(
            "BMP32 尺寸 {w}x{h} 超过官方上限 {}",
            crate::texture::MAX_SURFACE_DIM
        )));
    }
    let stride = w.saturating_mul(4);
    let Some(end) = data_off.checked_add(stride.saturating_mul(h)) else {
        return Some(Err("BMP32 像素区偏移溢出".to_string()));
    };
    if end > bytes.len() {
        return Some(Err(format!(
            "BMP32 像素区截断: need {end}, got {}",
            bytes.len()
        )));
    }
    let top_down = height < 0;
    let mut texture = match crate::texture::alloc_texture(w as u32, h as u32, [0, 0, 0, 0]) {
        Ok(texture) => texture,
        Err(diag) => return Some(Err(format!("{}: {}", diag.code, diag.detail))),
    };
    let rgba = &mut texture.rgba;
    let mut any_alpha = false;
    for y in 0..h {
        let src_y = if top_down { y } else { h - 1 - y };
        let row = &bytes[data_off + src_y * stride..data_off + (src_y + 1) * stride];
        let dst = &mut rgba[y * stride..(y + 1) * stride];
        for x in 0..w {
            let b = row[x * 4];
            let g = row[x * 4 + 1];
            let r = row[x * 4 + 2];
            let a = row[x * 4 + 3];
            any_alpha |= a != 0;
            dst[x * 4] = r;
            dst[x * 4 + 1] = g;
            dst[x * 4 + 2] = b;
            dst[x * 4 + 3] = a;
        }
    }
    if !any_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Some(Ok(texture))
}

/// `image` crate 解码(非 Android 的主路径,以及 Android 上 libpng 的回落)。
///
/// 在 Android 上把耗时打进 logcat(`[png]` 行):这是「立绘差分切换卡」
/// 的第一手证据 —— `preload` 的总耗时里解码占绝大多数(实测 >95%),
/// 只有拿到单张图的真实解码时间,才能判断瓶颈是否在解码器。
fn decode_with_image(bytes: &[u8]) -> Result<Texture, String> {
    #[cfg(target_os = "android")]
    let started = std::time::Instant::now();
    let mut reader = match image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()
    {
        Ok(reader) => reader,
        Err(error) => return Err(error.to_string()),
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(crate::texture::MAX_SURFACE_DIM);
    limits.max_image_height = Some(crate::texture::MAX_SURFACE_DIM);
    reader.limits(limits);
    let out = reader
        .decode()
        .map(|img| texture_from_rgba8(img.into_rgba8()))
        .map_err(|e| e.to_string());
    #[cfg(target_os = "android")]
    {
        let us = started.elapsed().as_micros();
        match &out {
            Ok(t) => log::warn!(
                target: "yu-kernel",
                "[png] image {}x{} {}us",
                t.width,
                t.height,
                us
            ),
            Err(e) => log::warn!(target: "yu-kernel", "[png] image failed {}us: {e}", us),
        }
    }
    out
}

/// 是否 PNG(按 8 字节签名判断,不做扩展名猜测)。
///
/// 只有 Android 的 libpng 分支用它;其它平台走 `image`,直接按内容嗅探,
/// 不需要这个判断。
#[cfg(target_os = "android")]
fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a])
}

fn display_bytes(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &b in bytes {
        if (0x20..0x7f).contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

/// 影片帧的合成缓存键。
///
/// 以 NUL 开头 ⇒ 不可能与真实资产 key 冲突(资产 key 是 CP932/ASCII 路径);
/// 同一 `(资产, 帧)` 解码一次,换帧才产生新条目。
fn movie_cache_key(asset: &[u8], frame: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(asset.len() + 8);
    key.extend_from_slice(b"\x00ymv\x00");
    key.extend_from_slice(asset);
    key.push(0);
    key.extend_from_slice(&frame.to_le_bytes());
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::SOLID_BLACK_PX;
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
    use yu_vfs::{Codec, MemSource};

    /// 造一个 `frames` 帧的 `YSMV` 容器(与官方产物同布局、同 XOR):
    /// 颜色段 = 3×2 的纯色 RGB JPEG,alpha 段 = 同尺寸灰度 JPEG。
    fn ymv_fixture(frames: u32, color: [u8; 3], alpha: u8) -> Vec<u8> {
        use yu_format::ymv::{decrypt_in_place, MAGIC};
        let mut color_jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut color_jpeg, 90)
            .encode(
                &image::RgbImage::from_pixel(3, 2, image::Rgb(color)).into_raw(),
                3,
                2,
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode color jpeg");
        let mut alpha_jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut alpha_jpeg, 90)
            .encode(
                &image::GrayImage::from_pixel(3, 2, image::Luma([alpha])).into_raw(),
                3,
                2,
                image::ExtendedColorType::L8,
            )
            .expect("encode alpha jpeg");
        let n = frames as usize;
        let tables_end = 0x20 + n * 12;
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&frames.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // alpha 标志
        out.extend_from_slice(&3u32.to_le_bytes()); // 宽
        out.extend_from_slice(&2u32.to_le_bytes()); // 高
        out.extend_from_slice(&30u32.to_le_bytes()); // fps
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut off = tables_end;
        for _ in 0..n {
            out.extend_from_slice(&(off as u32).to_le_bytes());
            off += color_jpeg.len() + alpha_jpeg.len();
        }
        for _ in 0..n {
            out.extend_from_slice(&(color_jpeg.len() as u32).to_le_bytes());
        }
        for _ in 0..n {
            out.extend_from_slice(&(alpha_jpeg.len() as u32).to_le_bytes());
        }
        for _ in 0..n {
            let mut c = color_jpeg.clone();
            let mut a = alpha_jpeg.clone();
            decrypt_in_place(&mut c);
            decrypt_in_place(&mut a);
            out.extend_from_slice(&c);
            out.extend_from_slice(&a);
        }
        out
    }

    /// `YMV[FRAME]`:颜色 JPEG + alpha 灰度 JPEG → RGBA8(官方 `0x45934c`)。
    #[test]
    fn movie_frame_composes_color_with_alpha_plane() {
        let mut store = store(
            &[(b"pac/sample2.ymv", ymv_fixture(3, [10, 200, 30], 64))],
            vec![ImageFormat::Png],
        );
        // 原 key 不带扩展名 ⇒ 走 `+.ymv` 探测(与 VM 侧同口径)。
        let tex = store.resolve_movie(b"pac/sample2", 0).expect("frame 0");
        assert_eq!((tex.width, tex.height), (3, 2));
        let px = tex.pixel(1, 1).expect("pixel");
        assert!((px[0] as i32 - 10).abs() <= 2, "R={}", px[0]);
        assert!((px[1] as i32 - 200).abs() <= 3, "G={}", px[1]);
        assert!((px[2] as i32 - 30).abs() <= 3, "B={}", px[2]);
        assert!((px[3] as i32 - 64).abs() <= 2, "A={}", px[3]);
        assert_eq!(
            store.resolved_path(b"\x00ymv\x00pac/sample2\x00\x00\x00\x00\x00"),
            Some(b"pac/sample2.ymv".as_slice())
        );
        // 同帧第二次命中缓存。
        let _ = store.resolve_movie(b"pac/sample2", 0).expect("cached");
        assert_eq!(store.decoded_count(), 1);
        // 换帧:新帧解码,旧帧从缓存摘掉(每资产只留最近一帧,防长片无界增长)。
        let _ = store.resolve_movie(b"pac/sample2", 2).expect("frame 2");
        assert_eq!(store.decoded_count(), 2);
        assert_eq!(store.cache_len(), 1, "影片每资产只保留最近一帧");
        // 回到旧帧:已不在缓存,重新解码(结果一致)。
        let back = store.resolve_movie(b"pac/sample2", 0).expect("frame 0 again");
        assert_eq!((back.width, back.height), (3, 2));
        assert_eq!(store.cache_len(), 1);
        // 越界帧不猜。
        let err = store
            .resolve_movie(b"pac/sample2", 3)
            .expect_err("frame out of range");
        assert_eq!(err.code, code::MOVIE);
    }

    #[test]
    fn movie_missing_asset_reports_missing() {
        let mut store = store(&[], vec![ImageFormat::Png]);
        let err = store
            .resolve_movie(b"pac/none", 0)
            .expect_err("missing movie");
        assert_eq!(err.code, code::MISSING);
        let issues = store.issues();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, b"pac/none".to_vec());
    }

    fn png_2x1() -> Vec<u8> {
        let img = RgbaImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 255, 0, 128])
            }
        });
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(img.as_raw(), 2, 1, ExtendedColorType::Rgba8)
            .expect("encode fixture png");
        out
    }

    fn png_solid(rgba: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_pixel(2, 1, Rgba(rgba));
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(img.as_raw(), 2, 1, ExtendedColorType::Rgba8)
            .expect("encode fixture png");
        out
    }

    fn store(files: &[(&[u8], Vec<u8>)], order: Vec<ImageFormat>) -> TextureStore {
        let mut source = MemSource::new(Codec::Cp932);
        for (path, bytes) in files {
            source.insert(path, bytes.clone()).expect("insert");
        }
        TextureStore::new(Box::new(source), Codec::Cp932, order)
    }

    /// 等后台预取把已提交的 key 全部取回。超时后继续(测试断言会暴露
    /// 预取是否真正生效;不允许"等不到就算过")。
    fn wait_prefetch_idle(store: &mut TextureStore) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            store.drain_prefetch();
            let idle = store
                .prefetch
                .as_ref()
                .is_some_and(|worker| worker.pending.is_empty());
            if idle {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn prefetch_decodes_off_thread_and_promotes_without_second_decode() {
        let mut store = store(&[(b"img/foo.png", png_2x1())], vec![ImageFormat::Png]);
        store.set_prefetch_enabled(false);
        assert_eq!(
            store.prefetch_request(&[b"img/foo".to_vec()]),
            0,
            "预取关闭时不得提交任何任务"
        );
        assert!(!store.prefetch_enabled());

        store.set_prefetch_enabled(true);
        assert!(store.prefetch_enabled());
        assert_eq!(store.prefetch_request(&[b"img/foo".to_vec()]), 1);
        wait_prefetch_idle(&mut store);
        let (hits, dropped, errors, bytes, pending) = store.prefetch_stats();
        assert_eq!((hits, dropped, errors, pending), (0, 0, 0, 0));
        assert!(bytes > 0, "后台结果必须进入预取池");
        assert_eq!(store.cache_len(), 0, "预取不得提前写主缓存");

        // 主路径采用预取结果:像素与同步解码一致,且不再解码第二次。
        let tex = store.resolve(b"img/foo").expect("resolve");
        assert_eq!((tex.width, tex.height), (2, 1));
        assert_eq!(tex.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(tex.pixel(1, 0), Some([0, 255, 0, 128]));
        assert_eq!(store.resolved_path(b"img/foo"), Some(b"img/foo.png".as_slice()));
        assert_eq!(store.decoded_count(), 1);
        assert_eq!(store.prefetch_stats().0, 1);
        let _ = store.resolve(b"img/foo").expect("cached");
        assert_eq!(store.decoded_count(), 1, "第二次必须命中主缓存");
    }

    #[test]
    fn prefetch_miss_falls_back_to_sync_load() {
        let mut store = store(&[], vec![ImageFormat::Png]);
        store.set_prefetch_enabled(true);
        // 缺失/坏 key 不提交(读包失败直接忽略,不污染诊断)。
        assert_eq!(store.prefetch_request(&[b"img/missing".to_vec()]), 0);
        assert!(store.resolve(b"img/missing").is_err());
        assert_eq!(store.prefetch_stats().2, 0, "读包失败不得计入解码失败");
    }

    #[test]
    fn prefetch_budget_drops_results_but_sync_path_still_works() {
        let mut store = store(
            &[
                (b"img/a.png", png_solid([1, 2, 3, 255])),
                (b"img/b.png", png_solid([4, 5, 6, 255])),
            ],
            vec![ImageFormat::Png],
        );
        store.set_prefetch_enabled(true);
        store.set_prefetch_budget_bytes(1);
        assert_eq!(
            store.prefetch_request(&[b"img/a".to_vec(), b"img/b".to_vec()]),
            2
        );
        wait_prefetch_idle(&mut store);
        assert_eq!(store.prefetch_stats().3, 0, "超预算结果不得留在池里");
        assert!(store.prefetch_stats().1 >= 1, "超预算必须计入丢弃");
        assert_eq!(store.cache_len(), 0);
        // 预取被丢弃不改变正确性:主路径照常同步解码。
        let tex = store.resolve(b"img/a").expect("sync fallback");
        assert_eq!(tex.pixel(0, 0), Some([1, 2, 3, 255]));
        assert_eq!(store.prefetch_stats().0, 0, "这次不是预取命中");
    }

    #[test]
    fn probes_in_frame_order_and_decodes_rgba8() {
        let mut store = store(
            &[(b"img/foo.png", png_2x1())],
            vec![ImageFormat::Bmp, ImageFormat::Png, ImageFormat::Jpg],
        );
        let tex = store.resolve(b"img/foo").expect("resolve");
        assert_eq!((tex.width, tex.height), (2, 1));
        assert_eq!(tex.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(tex.pixel(1, 0), Some([0, 255, 0, 128]));
        assert_eq!(
            store.resolved_path(b"img/foo"),
            Some(b"img/foo.png".as_slice())
        );
        // 第二次直接命中文档缓存,不再解码。
        let _ = store.resolve(b"img/foo").expect("cached resolve");
        assert_eq!(store.decoded_count(), 1);
        assert_eq!(store.cache_len(), 1);
    }

    #[test]
    fn existing_raw_key_is_tried_first() {
        let mut store = store(&[(b"img/bar.png", png_2x1())], vec![ImageFormat::Png]);
        let tex = store.resolve(b"img/bar.png").expect("raw key");
        assert_eq!(tex.width, 2);
    }

    /// `ソ`=`83 5C`：尾字节是 `\`。它不能被当成分隔符，否则 `cg/ソ.png`
    /// 的“最后组件”只剩 `.png`，会被判成无扩展名，原 key 不参与探测。
    #[test]
    fn cp932_trail_backslash_is_not_a_path_separator() {
        let key = b"cg/\x83\x5c.png";
        assert!(has_extension(key, Codec::Cp932));
        assert_eq!(last_component(key, Codec::Cp932), b"\x83\x5c.png");
        assert_eq!(known_extension_format(key), Some(ImageFormat::Png));
        assert!(!has_extension(b"cg/\x83\x5c", Codec::Cp932));
        assert_eq!(last_component(b"cg/\x83\x5c", Codec::Cp932), b"\x83\x5c");
    }

    #[test]
    fn cp932_name_with_extension_resolves_exact_key() {
        let mut store = store(&[(b"cg/\x83\x5c.png", png_2x1())], vec![ImageFormat::Png]);
        let tex = store.resolve(b"cg/\x83\x5c.png").expect("cp932 name");
        assert_eq!(tex.width, 2);
        assert_eq!(
            store.resolved_path(b"cg/\x83\x5c.png"),
            Some(b"cg/\x83\x5c.png".as_slice())
        );
    }

    /// 回归护栏：所有 CP932 lead 与尾字节 `0x5C`(`\`) 的组合都不得被当成
    /// 路径分隔符；带 `.png` 后缀时必须判为“有扩展名”。
    #[test]
    fn last_component_never_splits_trail_backslash() {
        for lead in (0x81u8..=0x9f).chain(0xe0..=0xfc) {
            let mut key = b"cg/".to_vec();
            key.push(lead);
            key.push(0x5c);
            assert_eq!(
                last_component(&key, Codec::Cp932),
                &[lead, 0x5c],
                "lead={lead:#04x} 被切开"
            );
            assert!(!has_extension(&key, Codec::Cp932));
            key.extend_from_slice(b".png");
            assert!(has_extension(&key, Codec::Cp932), "lead={lead:#04x}");
        }
    }

    #[test]
    fn parallel_preload_matches_sequential_and_caches() {
        let files = [
            (b"a/img.png".as_slice(), png_solid([1, 2, 3, 255])),
            (b"b/img.png".as_slice(), png_solid([4, 5, 6, 255])),
            (b"c/img.png".as_slice(), png_solid([7, 8, 9, 255])),
        ];
        let keys = vec![
            b"a/img".to_vec(),
            b"a/img".to_vec(),
            b"b/img".to_vec(),
            b"c/img".to_vec(),
            b"missing".to_vec(),
        ];
        let unique = [b"a/img".as_slice(), b"b/img", b"c/img"];

        // 基准:逐个 `resolve`(串行、按 key 独立解码)。
        let mut sequential = store(&files, vec![ImageFormat::Png]);
        for key in unique {
            sequential.resolve(key).expect("sequential");
        }
        let missing = sequential
            .resolve(b"missing")
            .expect_err("missing")
            .code
            .to_string();

        let mut parallel = store(&files, vec![ImageFormat::Png]);
        parallel.preload_parallel(&keys);
        assert_eq!(parallel.decoded_count(), 3);

        for key in unique {
            let want = sequential.resolve(key).expect("sequential");
            let got = parallel.resolve(key).expect("preloaded");
            assert_eq!(
                (got.width, got.height, got.rgba.as_slice()),
                (want.width, want.height, want.rgba.as_slice()),
                "并行结果必须与串行逐字节一致: {}",
                String::from_utf8_lossy(key)
            );
            assert_eq!(parallel.resolved_path(key), sequential.resolved_path(key));
        }
        assert_eq!(
            parallel.resolve(b"missing").expect_err("missing").code,
            missing
        );

        // 重复预热不得重解码(已在缓存中的 key 直接跳过)。
        parallel.preload_parallel(&keys);
        assert_eq!(parallel.decoded_count(), 3);
    }

    #[test]
    fn cache_budget_evicts_only_unreferenced() {
        let mut store = store(
            &[
                (b"a/img.png", png_solid([1, 2, 3, 255])),
                (b"b/img.png", png_solid([4, 5, 6, 255])),
            ],
            vec![ImageFormat::Png],
        );
        // 每张 2×1 RGBA = 8B;预算 = 一张。
        store.set_budget_bytes(8);
        let held = store.resolve_shared(b"a/img").expect("a");
        store.resolve(b"b/img").expect("b");
        assert_eq!(store.resident_bytes(), 16, "插入阶段不回收(允许本帧暂时超额)");
        assert_eq!(
            store.resolved_path(b"a/img"),
            Some(b"a/img.png".as_slice()),
            "图层/快照仍持有的纹理不得回收"
        );

        drop(held);
        store.set_budget_bytes(8);
        assert!(
            store.resolved_path(b"a/img").is_none(),
            "无外部引用后应被预算回收"
        );
        assert_eq!(store.resolved_path(b"b/img"), Some(b"b/img.png".as_slice()));
        assert_eq!(store.evicted_count(), 1);
        assert_eq!(store.resident_bytes(), 8);
        // 回收的 key 必须交给后端释放 GPU 纹理:两边不同步时 GPU 显存
        // 随「见过的资产种类」单调增长(手机越玩越卡的根因之一)。
        assert_eq!(store.take_evicted_keys(), vec![b"a/img".to_vec()]);
        assert!(
            store.take_evicted_keys().is_empty(),
            "取走一次后必须清空,否则后端每帧重复释放同一 key"
        );
    }

    #[test]
    fn live_assets_survive_budget_eviction() {
        let mut store = store(
            &[
                (b"a/img.png", png_solid([1, 2, 3, 255])),
                (b"b/img.png", png_solid([4, 5, 6, 255])),
            ],
            vec![ImageFormat::Png],
        );
        store.set_budget_bytes(8);
        store.resolve(b"a/img").expect("a");
        store.resolve(b"b/img").expect("b");
        // 插入发生在"本帧":第一次 begin_frame 只清除 fresh 豁免,
        // 让下一帧真正执行预算回收。
        store.begin_frame();
        // 预算 = 一张。`b` 的 LRU 时钟更新(更近),但 `a` 是本帧仍在场的
        // 资产:必须回收 `b`,不能回收 `a` 再让下一帧重解码(差分尖峰)。
        let live: FxHashSet<&[u8]> =
            std::iter::once(b"a/img".as_slice()).collect();
        store.begin_frame_with_live(&live);
        assert_eq!(
            store.resolved_path(b"a/img"),
            Some(b"a/img.png".as_slice()),
            "本帧仍在场的资产不得被预算回收"
        );
        assert!(store.resolved_path(b"b/img").is_none(), "非 live 资产按 LRU 回收");
        assert_eq!(store.evicted_count(), 1);
        assert_eq!(store.take_evicted_keys(), vec![b"b/img".to_vec()]);
    }

    #[test]
    fn preload_batch_survives_budget_until_next_frame() {        let mut store = store(
            &[
                (b"a/img.png", png_solid([1, 2, 3, 255])),
                (b"b/img.png", png_solid([4, 5, 6, 255])),
            ],
            vec![ImageFormat::Png],
        );
        store.set_budget_bytes(8);
        store.preload_parallel(&[b"a/img".to_vec(), b"b/img".to_vec()]);
        assert_eq!(store.resident_bytes(), 16, "预热允许本帧暂时超额");

        // 预热发生在渲染前:本帧 begin_frame 必须豁免刚插入的条目,
        // 否则渲染首用会重新解码。
        store.begin_frame();
        assert!(store.resolved_path(b"a/img").is_some());
        assert!(store.resolved_path(b"b/img").is_some());
        assert_eq!(store.resident_bytes(), 16);

        // 下一帧仍无引用 ⇒ 按 LRU 回收旧条目。
        store.begin_frame();
        assert!(store.resolved_path(b"a/img").is_none());
        assert_eq!(store.resolved_path(b"b/img"), Some(b"b/img.png".as_slice()));
        assert_eq!(store.resident_bytes(), 8);
    }

    #[test]
    fn missing_asset_has_diag_and_issue() {
        let mut store = store(&[], vec![ImageFormat::Png, ImageFormat::Bmp]);
        let err = store.resolve(b"nope").expect_err("must fail");
        assert_eq!(err.code, code::MISSING);
        let issues = store.issues();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].key, b"nope");
        assert_eq!(issues[0].code, code::MISSING);
        // 码表 2 项 + 通用追加的 `.webp` = 3 个候选。
        assert!(issues[0].detail.contains("已尝试 3 个候选"));
    }

    /// 包内名字按主机 ACP(GBK)落盘、脚本字面量是 CP932 时,原始字节
    /// miss 后按“同名 Unicode 唯一”回退到真实条目。
    #[test]
    fn resolves_same_name_in_other_encoding() {
        // 包内: cgsys/x/tip_s_／.png(GBK: A3 AF)
        // 脚本:cgsys/x/tip_s_／(CP932: 81 5E)
        let mut store = store(
            &[(b"cgsys/x/tip_s_\xa3\xaf.png", png_2x1())],
            vec![ImageFormat::Png],
        );
        let tex = store.resolve(b"cgsys/x/tip_s_\x81\x5e").expect("回退命中");
        assert_eq!(tex.width, 2);
        assert_eq!(
            store.resolved_path(b"cgsys/x/tip_s_\x81\x5e"),
            Some(b"cgsys/x/tip_s_\xa3\xaf.png".as_slice())
        );
        assert_eq!(store.name_fallback_hits(), 1);
    }

    /// 关掉兼容回退(或出现歧义)时,`asset.missing` 必须把“同名异码”
    /// 的条目指出来,便于当场识别坏包。
    #[test]
    fn missing_asset_reports_same_name_in_other_encoding_when_fallback_off() {
        let mut store = store(
            &[(b"cgsys/x/tip_s_\xa3\xaf.png", png_2x1())],
            vec![ImageFormat::Png],
        );
        store.set_name_fallback(false);
        let err = store
            .resolve(b"cgsys/x/tip_s_\x81\x5e")
            .expect_err("回退关闭时必须 miss");
        assert_eq!(err.code, code::MISSING);
        let detail = &store.issues()[0].detail;
        assert!(
            detail.contains("编码不同") && detail.contains("gbk"),
            "detail 必须指出 GBK 同名条目: {detail}"
        );
    }

    /// 原始字节命中优先:同名的 CP932/GBK 两条并存时,不得走回退。
    #[test]
    fn exact_bytes_win_over_encoding_fallback() {
        let mut store = store(
            &[
                (b"cgsys/x/tip_s_\xa3\xaf.png", png_solid([1, 2, 3, 255])),
                (b"cgsys/x/tip_s_\x81\x5e.png", png_solid([4, 5, 6, 255])),
            ],
            vec![ImageFormat::Png],
        );
        let tex = store.resolve(b"cgsys/x/tip_s_\x81\x5e").expect("exact");
        assert_eq!(tex.pixel(0, 0), Some([4, 5, 6, 255]));
        assert_eq!(store.name_fallback_hits(), 0);
    }

    #[test]
    fn decode_failure_is_terminal_for_first_hit() {
        let mut store = store(
            &[
                (b"broken.png", b"not a png".to_vec()),
                (b"broken.bmp", png_2x1()),
            ],
            vec![ImageFormat::Png, ImageFormat::Bmp],
        );
        let err = store.resolve(b"broken").expect_err("decode must fail");
        assert_eq!(err.code, code::DECODE);
        assert_eq!(store.decoded_count(), 0);
    }

    #[test]
    fn psb_is_reported_as_unsupported() {
        let mut store = store(&[(b"cg/x.psb", vec![0u8; 4])], vec![ImageFormat::Psb]);
        let err = store.resolve(b"cg/x").expect_err("psb unsupported");
        assert_eq!(err.code, code::UNSUPPORTED);
        assert_eq!(store.issues()[0].code, code::UNSUPPORTED);
    }

    #[test]
    fn solid_black_and_other_refs() {
        let mut store = store(&[], vec![ImageFormat::Png]);
        let black = store
            .resolve_ref(&TextureRef::SolidBlack1x1)
            .expect("solid");
        assert_eq!((black.width, black.height), (1, 1));
        // 不透明黑:该层在本作是**黑幕/遮挡板**,靠 `A` 淡入淡出。
        // 改成 alpha=0 会让黑幕提前消失(实测读档淡出缺失)。
        assert_eq!(black.pixel(0, 0), Some(SOLID_BLACK_PX));

        for texture in [
            TextureRef::None,
            TextureRef::Snapshot(yu_gfx::CopyId(1)),
            TextureRef::Offscreen(yu_gfx::LayerId::new(b":/W0/X".to_vec())),
        ] {
            let err = store.resolve_ref(&texture).expect_err("unsupported");
            assert_eq!(err.code, code::UNSUPPORTED);
        }
        assert!(store.issues().is_empty(), "非资产 ref 不进入缺失清单");
    }

    /// H-01:透明灰归一化在解码进资产缓存时原地完成一次;同 key 缓存复用
    /// 同一份像素(不每次 `CG[FILE]` 扫描/clone),注入资产同样归一化。
    #[test]
    fn decoded_asset_normalizes_transparent_gray_once_and_caches() {
        let pixels = [
            10, 20, 30, 0, // alpha=0 且 RGB 非零 → 0x808080,0
            1, 2, 3, 255, // 不透明像素保持不变
        ];
        let img = RgbaImage::from_raw(2, 1, pixels.to_vec()).expect("image");
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(img.as_raw(), 2, 1, ExtendedColorType::Rgba8)
            .expect("encode fixture png");
        let mut store = store(&[(b"img/mask.png", png)], vec![ImageFormat::Png]);
        let first = store.resolve_shared(b"img/mask").expect("resolve");
        assert_eq!(
            first.rgba,
            vec![0x80, 0x80, 0x80, 0, 1, 2, 3, 255],
            "解码缓存原地归一化透明灰"
        );
        let second = store.resolve_shared(b"img/mask").expect("cached resolve");
        assert!(std::sync::Arc::ptr_eq(&first, &second), "同 key 复用同一缓存像素");
        assert_eq!(store.decoded_count(), 1, "归一化/解析都不得二次解码");

        store.insert_rgba(b"injected", 1, 1, vec![9, 8, 7, 0]);
        let injected = store.resolve_shared(b"injected").expect("injected");
        assert_eq!(
            injected.rgba,
            vec![0x80, 0x80, 0x80, 0],
            "宿主注入的合成资产按同一表面口径归一化"
        );
    }

    /// 影片纹理覆盖时把旧缓冲还回来(解码线程复用),且新纹理内容正确。
    #[test]
    fn insert_rgba_returns_replaced_buffer() {
        let mut store = TextureStore::new(
            Box::new(MemSource::new(Codec::Cp932)),
            Codec::Cp932,
            Vec::new(),
        );
        // 首次注入没有旧缓冲。
        assert!(store.insert_rgba(b"movie", 1, 1, vec![1, 2, 3, 4]).is_none());
        let spare = store.insert_rgba(b"movie", 1, 1, vec![5, 6, 7, 8]);
        assert_eq!(spare.as_deref(), Some(&[1u8, 2, 3, 4][..]));
        let texture = store.resolve_shared(b"movie").expect("texture");
        assert_eq!(texture.rgba, vec![5, 6, 7, 8]);
    }
}

/// `TRIM` 的 alpha 包围盒(闭区间);全透明/空图返回 `None`。
///
/// 判据与 soft 后端 `apply_trim`、wgpu `trim_box` **逐像素同一套**:
/// 从外向内逐行/列扫,遇到「该行/列存在非零 alpha」就停;`mask` 位
/// 8=顶 / 4=底 / 2=左 / 1=右(手册 `cg/cgact.html` 例 22)。
///
/// 在资产自身的 CPU 像素上算(解码时已有),因此 wgpu 后端**不需要**
/// 把 GPU 纹理整张读回 —— 移动端 TBDR 上那一步实测 100~291ms/次。
#[must_use]
pub fn trim_bounds_of(tex: &Texture, mask: i64) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = (tex.width, tex.height);
    if w == 0 || h == 0 {
        return None;
    }
    let row_clear = |y: u32| -> bool {
        let row = (y as usize) * (w as usize) * 4;
        (0..w as usize).all(|x| tex.rgba[row + x * 4 + 3] == 0)
    };
    let col_clear = |x: u32| -> bool {
        (0..h as usize).all(|y| tex.rgba[(y * (w as usize) + x as usize) * 4 + 3] == 0)
    };
    let (mut top, mut bottom, mut left, mut right) = (0u32, 0u32, 0u32, 0u32);
    if mask & 8 != 0 {
        while top < h && row_clear(top) {
            top += 1;
        }
    }
    if mask & 4 != 0 {
        while bottom < h - top && row_clear(h - 1 - bottom) {
            bottom += 1;
        }
    }
    if mask & 2 != 0 {
        while left < w && col_clear(left) {
            left += 1;
        }
    }
    if mask & 1 != 0 {
        while right < w - left && col_clear(w - 1 - right) {
            right += 1;
        }
    }
    let new_w = w.saturating_sub(left + right);
    let new_h = h.saturating_sub(top + bottom);
    if new_w == 0 || new_h == 0 {
        // 全透明:官方「裁到 0」行为未取证,保守保持原样(同 soft `apply_trim`)。
        return None;
    }
    Some((left, top, left + new_w - 1, top + new_h - 1))
}

#[cfg(test)]
mod ydg_assembly_tests {
    use super::decode_asset;

    /// 一条 QOI_OP_RGBA 记录 + 结束标记;`pixels` 每项 RGBA。
    fn qoi(width: u32, height: u32, pixels: &[[u8; 4]]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"qoif");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.push(4);
        out.push(0);
        for px in pixels {
            out.push(0xff);
            out.extend_from_slice(px);
        }
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        out
    }

    /// 两片 2×1 瓦片纵向拼成 2×2 画布:第 0 片在上、第 1 片在下。
    #[test]
    fn ydg_vertical_tiles_are_assembled_into_one_image() {
        let top = qoi(2, 1, &[[10, 20, 30, 40], [10, 20, 30, 40]]);
        let bottom = qoi(2, 1, &[[50, 60, 70, 80], [50, 60, 70, 80]]);
        let table = 0x34 + 2 * 16;
        let mut ydg = vec![0u8; table];
        ydg[..12].copy_from_slice(b"YDG\0YU-RIS\0\0");
        let total = table + top.len() + bottom.len();
        ydg[0x14..0x18].copy_from_slice(&(total as u32).to_le_bytes());
        ydg[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
        ydg[0x22..0x24].copy_from_slice(&2u16.to_le_bytes());
        ydg[0x30..0x34].copy_from_slice(&2u32.to_le_bytes());
        ydg[0x34..0x38].copy_from_slice(&(table as u32).to_le_bytes());
        ydg[0x38..0x3c].copy_from_slice(&(top.len() as u32).to_le_bytes());
        ydg[0x3c] = 0; // QOI
        ydg[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes());
        let second = table + top.len();
        ydg[0x44..0x48].copy_from_slice(&(second as u32).to_le_bytes());
        ydg[0x48..0x4c].copy_from_slice(&(bottom.len() as u32).to_le_bytes());
        ydg[0x4c] = 0;
        ydg[0x4e..0x50].copy_from_slice(&1u16.to_le_bytes());
        ydg.extend_from_slice(&top);
        ydg.extend_from_slice(&bottom);

        let texture =
            decode_asset(&ydg, crate::RenderTuning::default()).expect("decode ydg");
        assert_eq!((texture.width, texture.height), (2, 2));
        assert_eq!(&texture.rgba[0..4], &[10, 20, 30, 40]);
        assert_eq!(&texture.rgba[8..12], &[50, 60, 70, 80]);
    }
}

#[cfg(test)]
mod ydg_real_sample_tests {
    use super::{decode_asset, decode_bmp32_bgra};

    /// 真实 32bpp BI_RGB BMP 样本:必须保留透明与不透明像素(不能全 255)。
    #[test]
    fn real_bmp32_sample_preserves_alpha() {
        let Ok(path) = std::env::var("YURIS_SAMPLE_BMP32") else {
            eprintln!("skip: 未设置 YURIS_SAMPLE_BMP32");
            return;
        };
        let bytes = std::fs::read(&path).expect("read bmp32 sample");
        let t = decode_asset(&bytes, crate::RenderTuning::default()).expect("decode bmp32");
        let transparent = t.rgba.chunks_exact(4).filter(|p| p[3] == 0).count();
        let opaque = t.rgba.chunks_exact(4).filter(|p| p[3] == 255).count();
        assert!(transparent > 0, "样本应含透明像素: {transparent}");
        assert!(opaque > 0, "样本应含不透明像素: {opaque}");
    }

    /// 真实 `<v500-relirium>` 标题背景:4 片 1920×270 拼成 1920×1080。
    fn bmp32(w: i32, h: i32, pixels: &[[u8; 4]]) -> Vec<u8> {
        let mut out = vec![0u8; 54];
        out[0..2].copy_from_slice(b"BM");
        let file_len = 54 + pixels.len() * 4;
        out[2..6].copy_from_slice(&(file_len as u32).to_le_bytes());
        out[10..14].copy_from_slice(&54u32.to_le_bytes());
        out[14..18].copy_from_slice(&40u32.to_le_bytes());
        out[18..22].copy_from_slice(&w.to_le_bytes());
        out[22..26].copy_from_slice(&h.to_le_bytes());
        out[26..28].copy_from_slice(&1u16.to_le_bytes());
        out[28..30].copy_from_slice(&32u16.to_le_bytes());
        for px in pixels {
            out.extend_from_slice(px);
        }
        out
    }

    /// 32bpp BI_RGB BMP 的第 4 字节按 α 读取;全 0 α 回退不透明。
    #[test]
    fn bmp32_bi_rgb_uses_alpha_channel() {
        // 2×2,正高度 = 自下而上;像素为 BGRA。
        let pixels = [
            [10, 20, 30, 0],
            [40, 50, 60, 128],
            [70, 80, 90, 255],
            [100, 110, 120, 255],
        ];
        let t = decode_bmp32_bgra(&bmp32(2, 2, &pixels)).unwrap().unwrap();
        assert_eq!((t.width, t.height), (2, 2));
        assert_eq!(&t.rgba[0..4], &[90, 80, 70, 255]);
        assert_eq!(&t.rgba[4..8], &[120, 110, 100, 255]);
        assert_eq!(&t.rgba[8..12], &[30, 20, 10, 0]);
        assert_eq!(&t.rgba[12..16], &[60, 50, 40, 128]);

        let opaque = decode_bmp32_bgra(&bmp32(1, 1, &[[1, 2, 3, 0]]))
            .unwrap()
            .unwrap();
        assert_eq!(&opaque.rgba[..], &[3, 2, 1, 255]);
    }

    /// 畸形/超大图头在解码前拒绝：不按畸形尺寸巨量分配，也不 abort。
    #[test]
    fn decode_asset_rejects_oversized_and_truncated_images() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&8193u32.to_be_bytes());
        png.extend_from_slice(&1u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let err = decode_asset(&png, crate::RenderTuning::default()).unwrap_err();
        assert!(err.contains("超过官方上限"), "{err}");

        // 合法小尺寸但 IDAT 截断：返回 Err，不 panic / abort。
        let mut truncated = Vec::new();
        truncated.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        truncated.extend_from_slice(&13u32.to_be_bytes());
        truncated.extend_from_slice(b"IHDR");
        truncated.extend_from_slice(&2u32.to_be_bytes());
        truncated.extend_from_slice(&2u32.to_be_bytes());
        truncated.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        truncated.extend_from_slice(&0u32.to_be_bytes());
        truncated.extend_from_slice(b"IDAT");
        assert!(decode_asset(&truncated, crate::RenderTuning::default()).is_err());

        // BMP32 超限尺寸同样拒绝（即使像素区数据完整）。
        let mut bmp = bmp32(1, 1, &[[1, 2, 3, 255]]);
        bmp[18..22].copy_from_slice(&8193i32.to_le_bytes());
        let err = decode_asset(&bmp, crate::RenderTuning::default()).unwrap_err();
        assert!(err.contains("超过官方上限"), "{err}");
    }

    /// 缺样本时显式跳过并打印(不“空跑通过”)。
    #[test]
    fn real_title_background_decodes_full_canvas() {
        let Ok(path) = std::env::var("YURIS_SAMPLE_YDG_BACK") else {
            eprintln!("skip: 未设置 YURIS_SAMPLE_YDG_BACK");
            return;
        };
        let bytes = std::fs::read(&path).expect("read ydg sample");
        let texture = decode_asset(&bytes, crate::RenderTuning::default()).expect("decode");
        assert_eq!((texture.width, texture.height), (1920, 1080));
        let opaque = texture.rgba.chunks_exact(4).filter(|p| p[3] > 0).count();
        assert!(opaque > 1920 * 1080 / 2, "背景应大部分不透明: {opaque}");
        let non_black = texture
            .rgba
            .chunks_exact(4)
            .filter(|p| p[0] > 16 || p[1] > 16 || p[2] > 16)
            .count();
        assert!(non_black > 1920 * 1080 / 2, "背景应大部分非黑: {non_black}");
    }
}
