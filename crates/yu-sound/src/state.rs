//! 声音域状态机：层表 + 注入时钟推进 + SOUNDINFO 查询。
//!
//! 证据等级（详见 `docs/sound-ledger.md`）：
//! - **Confirmed（静态 REA + 手册）**：层 ID 键、扩展名探测序、E/PLAY/PAUSE/
//!   VOLUME/PAN/PITCH/LOOP/START/RESTART/END/FADE 的字段与公式、
//!   LOOPCOUNT 在 END 边界 +1、LOOP=N 在计数达到 N 时停止并清零、
//!   TIME = 播放位置(ms)、TOTALTIME = 总长(ms)、CODEC/FILETYPE 枚举、
//!   DATALEFT/DATARIGHT 的帧采样（REA `0x44fe3c`/`0x44ff58`；手册无页）。
//! - **Confirmed（REA + 运行时，台账 N0-14）**：层 ID 是路径树
//!   （`path::normalize`，前缀 `S0`）、节点按“带 FILE 建叶子 / 末尾 `/`
//!   建容器”创建、有效音量沿祖先链逐级 `>>8` 折叠
//!   （`effective_for_key`）、`SOUNDEND` 只释放声音对象不删节点。
//! - **Likely（静态可读、缺动态对拍）**：负 START/RESTART 延迟期间的
//!   TIME/PLAY 返回值（DIV-SND-002；延迟累加器 `+0x190/+0x194` 本身已
//!   字节级取证）；默认音量 256；ID 含空格被拒（调用方 flag 为栈残值）。
//! - **Unverified**：重采样插值、混音限幅。
//! - **aligned-stub**：MIDI/MIDIEND/MIDIINFO（官方 `0x44aa40/60/80`）、
//!   CDDA（`0x429fb0`）——官方处理体是空桩，内核同型对齐。
//! - **unsupported-by-official**：`SOUND[SPEED=]`（yscm 槽 13，
//!   处理体 `0x44e1e8` 从不读 `0x68416d`，静默忽略）。

use std::cell::{RefCell, RefMut};
use std::collections::BTreeMap;
use std::sync::Arc;

use yu_log::Diag;
use yu_rt::value::Value;

use crate::decode::{decode, Codec, Pcm};
use crate::error::{self, code};
use crate::loader::SoundLoader;
use crate::meta;
use crate::stream::{Stream, StreamCounters, LEAD_MS};

/// 引擎 `+0x105` 的内部文件类型（**不是**对外 CODEC）。
///
/// 0.495 处理体：FILE 解析结果 5 → `+0x105=2`，6 → `+0x105=1`；
/// 解码器再写 `+0x107`（对外 CODEC 0/1/2）。旧线 v494 的
/// “FILETYPE OGG=1/WAVE=2” 就是这个内部字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    None,
    Ogg = 1,
    Wav = 2,
}

impl FileType {
    pub const fn value(self) -> i64 {
        self as i64
    }
}

/// 播放状态；数值与引擎 `+0x108` 对齐。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayState {
    Stopped = 0,
    Loaded = 1,
    Playing = 2,
    Steady = 3,
    FadingOut = 4,
}

impl PlayState {
    /// 引擎 `SOUNDINFO[PLAY]`：`+0x108 ∈ {2,3,4}` 为 1。
    pub const fn audible(self) -> bool {
        matches!(
            self,
            PlayState::Playing | PlayState::Steady | PlayState::FadingOut
        )
    }
}

#[derive(Clone, Debug)]
struct Fade {
    active: bool,
    start_ms: i64,
    duration_ms: i64,
    from: i64,
    to: i64,
}

impl Fade {
    const fn none() -> Self {
        Self {
            active: false,
            start_ms: 0,
            duration_ms: 0,
            from: 0,
            to: 0,
        }
    }
}

/// 解码器建立的格式元数据（引擎 `+0x105/+0x107/+0x1ba/+0x1bc/+0x1c6`）。
///
/// 卸载（type 0xe → `0x423940`）只释放 PCM 缓冲，**不清**这些字段；
/// 因此 `EXIST/CODEC/CHANNEL/BIT/SAMPLING` 在卸载后仍返回旧值。
#[derive(Clone, Debug)]
struct SoundMeta {
    file_type: FileType,
    codec: Codec,
    channels: u16,
    bits: u16,
    sample_rate: u32,
}


/// 一个声音层 = 引擎 `layer->+0x34` 的声音对象 + 名字节点。
///
/// 不实现 `Clone`:`Stream` 持有解码器/窗口,拷贝它会复制解码状态(无意义)。
#[derive(Debug)]
pub struct Layer {
    /// 路径容器节点（引擎 `+0x30 = 1`）：由 `SOUND[ID="BGM/" …]` 这类
    /// 以 `/` 结尾、不带 FILE 的命令建出（`0x44f08e`），没有自己的解码流。
    /// 音量/`E` 沿树向下继承（台账 N0-14）。
    container: bool,
    /// `SOUND[FILE=]` 的原始参数（`SOUNDINFO[FILE]` 的来源；见台账 N0-7）。
    file_arg: Vec<u8>,
    /// 扩展名探测后真正命中的名字（诊断/渲染用，不对外查询）。
    resolved: Vec<u8>,
    /// 解码器元数据；卸载后保留（引擎 `+0x105…` 不被 `0x423940` 清）。
    meta: Option<SoundMeta>,
    enabled: bool,
    state: PlayState,
    paused: bool,
    loop_setting: i64,
    loop_count: i64,
    fade_ms: i64,
    start_ms: i64,
    restart_ms: i64,
    end_ms: i64,
    pan: i64,
    pitch: i64,
    /// `SOUNDINFO[VOLUME]` = 引擎 `+0x148`（淡变中的**当前**音量）。
    volume_current: i64,
    /// 引擎 `+0x150`（淡变目标）。
    volume_target: i64,
    /// 流式音源(官方:头部 + 0.5s 环;WAVE/ACM 为整段样本)。
    ///
    /// `RefCell` 只为让 `mixer::render(&self)` 能按需解码 —— 状态机本身
    /// 始终在 `SoundState` 的互斥锁内单线程执行。
    stream: RefCell<Option<Box<Stream>>>,
    position_ms: i64,
    /// 块间连续播放头(毫秒,浮点)。`position_ms` 是它的整数投影。
    /// 旧实现每个音频块都从整数毫秒重开,块边界最多 1ms 相位跳变。
    playhead_ms: f64,
    total_ms: i64,
    fade: Fade,
    /// 负 START/RESTART 的延迟剩余（毫秒；0 = 无延迟）。
    ///
    /// 引擎侧是 64 位**字节**累加器 `+0x190/+0x194`（REA `0x423f9c/0x424424`）：
    /// `delay_bytes += |param_ms| * bytes_per_sec / 1000`，再按 block align
    /// 向下取整。换算回 ms 与 `|param_ms|` 只差一个 block 对齐的亚毫秒截断，
    /// 故以 ms 存储并用浮点消除块间累加误差。
    delay_ms: f64,
}

impl Layer {
    fn new() -> Self {
        Self {
            container: false,
            file_arg: Vec::new(),
            resolved: Vec::new(),
            meta: None,
            enabled: true,
            state: PlayState::Stopped,
            paused: false,
            loop_setting: 0,
            loop_count: 0,
            fade_ms: 0,
            start_ms: 0,
            restart_ms: 0,
            end_ms: 0,
            // 手册只给 PAN/PITCH 默认 256；VOLUME 未写默认。引擎停止时把
            // 音量字段重置为 0x100，故取 256（Likely，见台账 N0-6）。
            pan: 256,
            pitch: 256,
            volume_current: 256,
            volume_target: 256,
            stream: RefCell::new(None),
            position_ms: 0,
            playhead_ms: 0.0,
            total_ms: 0,
            fade: Fade::none(),
            delay_ms: 0.0,
        }
    }

    /// 路径容器节点：引擎在建路径时给中间段分配的节点（`+0x30 = 1`），
    /// 自带一个空的 0x1d0 声音对象（`0x462566..0x462582`）。
    fn container() -> Self {
        let mut layer = Self::new();
        layer.container = true;
        layer
    }

    /// 是否路径容器（引擎 `+0x30`）。
    pub fn is_container(&self) -> bool {
        self.container
    }

    pub fn file_type(&self) -> FileType {
        self.meta
            .as_ref()
            .map(|m| m.file_type)
            .unwrap_or(FileType::None)
    }

    pub fn state(&self) -> PlayState {
        self.state
    }

    pub fn loop_count(&self) -> i64 {
        self.loop_count
    }

    pub fn position_ms(&self) -> i64 {
        self.position_ms
    }

    /// 块间连续播放头(毫秒,浮点);混音从它开始,不再每块取整。
    pub(crate) fn playhead_ms(&self) -> f64 {
        self.playhead_ms
    }

    fn set_position(&mut self, ms: i64) {
        self.position_ms = ms;
        self.playhead_ms = ms as f64;
        // 定位是懒的(重建 OGG reader + 解码到目标),在混音/预取时执行;
        // PLAY/START/RESTART/循环回绕都不在 tick 里解码。
        if let Some(stream) = self.stream.get_mut() {
            stream.request_seek_ms(ms);
        }
    }

    pub fn total_ms(&self) -> i64 {
        self.total_ms
    }

    pub fn loop_setting(&self) -> i64 {
        self.loop_setting
    }

    /// 流式音源(可变借用;混音/按需解码用)。
    pub(crate) fn stream_mut(&self) -> RefMut<'_, Option<Box<Stream>>> {
        self.stream.borrow_mut()
    }

    /// 是否持有解码流(混音前判定容器层是否真的没有可混样本)。
    pub(crate) fn has_stream(&self) -> bool {
        self.stream.borrow().is_some()
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused
    }

    pub(crate) fn pan(&self) -> i64 {
        self.pan
    }

    pub(crate) fn pitch(&self) -> i64 {
        self.pitch
    }

    pub(crate) fn end_ms(&self) -> i64 {
        self.end_ms
    }

    pub(crate) fn restart_ms(&self) -> i64 {
        self.restart_ms
    }

    /// 剩余延迟（毫秒）；混音端用它把延迟窗口渲染成静音。
    pub(crate) fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    /// 当前可听音量（0..256）：E=0 时强制 0（引擎 `+0x106` × `+0x148`）。
    pub fn audible_volume(&self) -> i64 {
        if self.enabled {
            self.volume_current.clamp(0, 256)
        } else {
            0
        }
    }
}

/// 层快照（诊断/真实语料验证用；不参与查询语义）。
#[derive(Clone, Debug)]
pub struct SoundSnapshot {
    pub id: Vec<u8>,
    pub file: Vec<u8>,
    pub state: PlayState,
    pub time_ms: i64,
    pub total_ms: i64,
    pub loop_setting: i64,
    pub loop_count: i64,
    pub volume: i64,
    /// 沿祖先链折叠后的有效音量（引擎 `FUN_00424dfc`）。
    pub effective_volume: i64,
    pub pan: i64,
    pub pitch: i64,
    pub enabled: bool,
    pub paused: bool,
    pub container: bool,
}

/// `SOUND` 的按名参数（`yu-rt` 的 `DomainArg` 转换后）。
#[derive(Clone, Debug, Default)]
pub struct SoundCommand {
    pub id: Vec<u8>,
    /// `FILE` 的字符串值(类型不符时保持 `None`)。
    pub file: Option<Vec<u8>>,
    /// `FILE` 参数**是否出现**。官方建节点规则按参数槽存在性判定
    /// (`0x684162 != 0`,`0x44ef57`),与值能否解析成字符串无关。
    pub file_present: bool,
    pub e: Option<i64>,
    pub play: Option<i64>,
    pub pause: Option<i64>,
    pub fade: Option<i64>,
    pub start: Option<i64>,
    pub restart: Option<i64>,
    pub end: Option<i64>,
    pub loop_: Option<i64>,
    pub volume: Option<i64>,
    pub pan: Option<i64>,
    pub pitch: Option<i64>,
    // 0.495 yscm 槽 13 `SPEED`：官方 SOUND 处理体（`0x44e1e8`）只读
    // `0x684160..0x68416c`（参数 0..12），从不读 `0x68416d` ⇒ 静默忽略
    // （unsupported-by-official，DIV-SND-001/台账 §3）。宿主不建模该参数。
}

/// SOUNDINFO 单字段查询。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryField {
    Exist,
    E,
    Play,
    Pause,
    Volume,
    Pan,
    Pitch,
    FileType,
    File,
    Start,
    Restart,
    End,
    Loop,
    LoopCount,
    Time,
    TotalTime,
    Channel,
    Bit,
    Sampling,
    DataLeft,
    DataRight,
    Codec,
}

impl QueryField {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "EXIST" => Self::Exist,
            "E" => Self::E,
            "PLAY" => Self::Play,
            "PAUSE" => Self::Pause,
            "VOLUME" => Self::Volume,
            "PAN" => Self::Pan,
            "PITCH" => Self::Pitch,
            "FILETYPE" => Self::FileType,
            "FILE" => Self::File,
            "START" => Self::Start,
            "RESTART" => Self::Restart,
            "END" => Self::End,
            "LOOP" => Self::Loop,
            "LOOPCOUNT" => Self::LoopCount,
            "TIME" => Self::Time,
            "TOTALTIME" => Self::TotalTime,
            "CHANNEL" => Self::Channel,
            "BIT" => Self::Bit,
            "SAMPLE" | "SAMPLING" => Self::Sampling,
            "DATALEFT" => Self::DataLeft,
            "DATARIGHT" => Self::DataRight,
            "CODEC" => Self::Codec,
            _ => return None,
        })
    }

    /// 引擎 SOUNDINFO 处理体的固定检查顺序（REA `0x44f4bc`）。
    /// 前 7 项（`Exist..Pitch`）短路；其余按此顺序连续写，后者覆盖前者。
    pub const fn order(self) -> u8 {
        match self {
            Self::Exist => 0,
            Self::E => 1,
            Self::Play => 2,
            Self::Pause => 3,
            Self::Volume => 4,
            Self::Pan => 5,
            Self::Pitch => 6,
            Self::FileType => 7,
            Self::File => 8,
            Self::Start => 9,
            Self::Restart => 10,
            Self::End => 11,
            Self::Loop => 12,
            Self::LoopCount => 13,
            Self::Time => 14,
            Self::TotalTime => 15,
            Self::Channel => 16,
            Self::Bit => 17,
            Self::Sampling => 18,
            Self::DataLeft => 19,
            Self::DataRight => 20,
            Self::Codec => 21,
        }
    }
}

/// 引擎 SOUNDINFO 检查顺序的字段全集(`QueryField::order` 的逆映射,
/// 下标 = 顺序号 0..=21)。查询用位集按此序迭代,见 [`SoundState::query`]。
const QUERY_FIELDS_IN_ORDER: [QueryField; 22] = [
    QueryField::Exist,
    QueryField::E,
    QueryField::Play,
    QueryField::Pause,
    QueryField::Volume,
    QueryField::Pan,
    QueryField::Pitch,
    QueryField::FileType,
    QueryField::File,
    QueryField::Start,
    QueryField::Restart,
    QueryField::End,
    QueryField::Loop,
    QueryField::LoopCount,
    QueryField::Time,
    QueryField::TotalTime,
    QueryField::Channel,
    QueryField::Bit,
    QueryField::Sampling,
    QueryField::DataLeft,
    QueryField::DataRight,
    QueryField::Codec,
];

/// 声音解码计数(逐帧增量;`take_decode_stats` 取走即清零)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeStats {
    /// WAVE/ACM 整段装载次数(OGG 不再整段解码,恒 0)。
    pub full_decodes: u64,
    /// 解码耗时(微秒;装载整段 + tick 预取 + 音频回调兜底)。
    pub decode_us: u64,
    /// 其中落在 **tick 线程**的部分(装载 + 预取;验收口径)。
    pub tick_decode_us: u64,
    /// OGG 流式解出的 PCM 帧数。
    pub decoded_frames: u64,
    /// 定位次数与耗时(PLAY/START/RESTART/循环回绕)。
    pub seeks: u64,
    pub seek_us: u64,
    /// 单次定位 >2ms 的次数(大 START/RESTART 的代价,正常为 0)。
    pub slow_seeks: u64,
    /// 需要样本但窗口未覆盖的次数(解码错误/异常;正常播放为 0)。
    pub underruns: u64,
    /// 流内解码错误次数(已转 Diag)。
    pub decode_errors: u64,
}

/// 声音域状态机。单线程；播放位置只由 [`SoundState::advance`] 的注入时钟
/// 推进；解码按官方架构流式进行(tick 侧预取 0.5s,音频回调按需兜底)。
pub struct SoundState {
    layers: BTreeMap<Vec<u8>, Layer>,
    loader: Box<dyn SoundLoader>,
    /// WAVE/ACM 整段样本缓存(按解析后的文件名)。
    ///
    /// OGG 不再整段解码(官方 `0x422ab0` 只 `ov_open`+`ov_time_total`,
    /// `0x422c65` 建 0.5s 环;见 `stream` 模块),所以不进这个缓存。
    /// WAVE PCM / ACM 官方是 mmio 直读 / 一次 ACM 转换,整段样本在手;
    /// 同文件反复装载(SE 复用)命中后共享 `Arc`,不再重复读/转换。
    pcm_cache: BTreeMap<Vec<u8>, std::sync::Arc<Pcm>>,
    pcm_cache_bytes: usize,
    /// 候选名探测结果缓存(`SOUND[FILE]` 原字节 → 命中的候选名,`None` = 全不中)。
    ///
    /// `load_file` 每次都要按扩展名顺序探测(`.ogg` → `.wav` …),每次探测都是
    /// 一次 VFS 查找(压缩条目还要整解压)。菜单开合帧 `SOUND` 可达 205 次且
    /// 大量重复同一批音效,实测单条 17~86µs。
    ///
    /// 只缓存**名字解析**(哪个候选存在),不缓存文件内容 —— 内容由下面的
    /// `pcm_cache`(WAVE/ACM)与流解码器各自负责。语义等价:同一 `FILE` 参数
    /// 在包内解析出的候选名不会变(数据目录在本进程内不变)。
    resolve_cache: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// `resolve_cache` 命中次数(诊断)。
    resolve_cache_hits: u64,
    /// PCM 缓存命中次数(诊断:「重复 SOUND 只解一次」的计数证据)。
    pcm_cache_hits: u64,
    clock_ms: i64,
    /// 设备回调驱动位置时,`advance(now_ms)` 只更新时钟,不推进层。
    external_clock: bool,
    diags: Vec<Diag>,
    frame: u64,
    /// 流解码计数(所有层共享;`render` 是 `&self`,用原子量跨线程记账)。
    stream_counters: Arc<StreamCounters>,
    /// 被硬削波(超出 ±1.0)的样本数累计。
    ///
    /// 非零 = 混音增益结构不对(多层叠加过量)。直接听感是刺耳爆音,与
    /// 欠载/解码失败是**不同**的故障类别,必须分开计数才不会互相掩盖。
    pub(crate) clipped_samples: std::sync::atomic::AtomicU64,
    /// 硬实时路径因「已解码窗口未覆盖」而整块静音的样本数累计。
    ///
    /// 与 `clipped`、设备侧断供是三个**互不相同**的故障类别:
    /// - `clipped` = 混音叠加过量(削波);
    /// - 本计数 = 源未就绪(预取跟不上 ⇒ 块边界静音 ⇒ 听感断续);
    /// - 设备侧短供 = 环形缓冲被抽干(线程调度/宿主转发)。
    ///
    /// 三者必须分开计量,否则无法判断爆音究竟出在混音还是交付。
    pub(crate) rt_silence_samples: std::sync::atomic::AtomicU64,
    /// 硬实时路径「单帧落到窗口外」而跳过的样本数累计(逐帧静音)。
    ///
    /// 与 `rt_silence_samples`(整块静音)分开:单帧丢失在块内不被察觉,
    /// 但每帧都是 20µs 的缺口,密集出现就是持续的"刺啦"。
    pub(crate) rt_miss_samples: std::sync::atomic::AtomicU64,
    /// 影片音频(MP2 解码后的 PCM 环;设备回调零分配混音)。
    ///
    /// `RefCell` 与 `Layer::stream` 同理由:`render_with(&self)` 需要消费环,
    /// 而状态机本身始终在 `SoundState` 的互斥锁内单线程执行。
    pub(crate) movie: std::cell::RefCell<crate::movie::MovieAudio>,
    /// 调试用:混音输出的原始样本(诊断爆音时抓波形分析;`None` = 未抓取)。
    pub(crate) debug_capture: std::sync::Mutex<Option<Vec<f32>>>,
    /// 抓取开关的无锁快照(`debug_capture` 的伴生标志)。
    ///
    /// 抓取默认关闭,但音频回调每块都要加/解一次互斥量才能发现"没在抓"。
    /// `render` 先 relaxed 读本标志,只有抓取中才去碰锁。
    pub(crate) capture_active: std::sync::atomic::AtomicBool,
    /// WAVE/ACM 整段装载次数(逐帧增量)。
    full_decodes: u64,
    /// 本帧落在 tick 线程的解码耗时(装载 + 预取;逐帧增量)。
    tick_decode_us: u64,
    /// 候选名是否追加 `.opus`。
    ///
    /// 官方 0.500 exe 的声音扩展名表(`0x1d95e0`)是
    /// `.wav/.ogg/.opus`;旧表(0.495 及更早)只有 `.ogg/.wav`。
    /// 由引擎按 `SemanticProfile::is_v555_family()` 设置(不按游戏名特化)。
    probe_opus: bool,
}

const DIAG_CAP: usize = 4096;


/// 解码缓存上限(采样字节,含帧副本)。超出后不再插入新条目(已有命中仍生效)。
const PCM_CACHE_CAP: usize = 96 * 1024 * 1024;

/// 候选名解析缓存条目上限。键是脚本原始 `FILE` 字节;正常作品是几百条
/// 量级,上限只防病态脚本用无限变体把表撑大。满了清空重来:命中率回落
/// 只影响性能,探测结果与诊断文本不变。
const RESOLVE_CACHE_CAP: usize = 4096;

impl SoundState {
    pub fn new(loader: Box<dyn SoundLoader>) -> Self {
        // 官方声音初始化建根层 `S0`（`0x4625be` 用前缀建路径，节点自带
        // 声音对象，`+0x30 = 1`）；脚本的 `SOUND[ID=":/S0/"]` 就是这个节点，
        // 主音量经它向全树继承（台账 N0-14）。
        let mut layers = BTreeMap::new();
        layers.insert(crate::path::SOUND_ROOT.to_vec(), Layer::container());
        Self {
            layers,
            loader,
            pcm_cache: BTreeMap::new(),
            pcm_cache_bytes: 0,
            resolve_cache: BTreeMap::new(),
            resolve_cache_hits: 0,
            pcm_cache_hits: 0,
            clock_ms: 0,
            external_clock: false,
            diags: Vec::new(),
            frame: 0,
            stream_counters: Arc::new(StreamCounters::default()),
            debug_capture: std::sync::Mutex::new(None),
            capture_active: std::sync::atomic::AtomicBool::new(false),
            clipped_samples: std::sync::atomic::AtomicU64::new(0),
            rt_silence_samples: std::sync::atomic::AtomicU64::new(0),
            rt_miss_samples: std::sync::atomic::AtomicU64::new(0),
            movie: std::cell::RefCell::new(crate::movie::MovieAudio::new()),
            full_decodes: 0,
            tick_decode_us: 0,
            probe_opus: false,
        }
    }

    /// 声音候选扩展名是否含 `.opus`(0.500/0.555 商业族)。
    ///
    /// 必须在装载任何文件前设置;引擎在构造 `SoundState` 后立刻按
    /// `SemanticProfile::is_v555_family()` 调用。已解析的候选缓存不受影响
    /// (本进程里同名文件的候选集不会变,设置只发生在启动期)。
    pub fn set_probe_opus(&mut self, on: bool) {
        self.probe_opus = on;
        if !on {
            // 关闭时清掉可能带 `.opus` 的解析缓存,避免沿用错误候选。
            self.resolve_cache.clear();
        }
    }

    /// 追加影片音频(交错 i16;`info.sample_rate`/`channels` 由影片后端交付)。
    ///
    /// 与 SOUND 层树独立:音量由 `MOVIE[VOLUME]`(COM/DSBVOLUME 曲线)控制,
    /// 混合在设备回调内完成。
    pub fn movie_audio_push(&mut self, info: yu_rt::event::MovieAudioInfo, samples: &[i16]) {
        self.movie
            .get_mut()
            .push(info.sample_rate, info.channels, samples);
    }

    /// 追加影片音频并记录块末端源 PTS(秒);可听位置由读头 PTS 反推。
    pub fn movie_audio_push_with_pts(
        &mut self,
        info: yu_rt::event::MovieAudioInfo,
        samples: &[i16],
        end_pts: Option<f64>,
    ) {
        self.movie
            .get_mut()
            .push_with_pts(info.sample_rate, info.channels, samples, end_pts);
    }

    /// `MOVIE[VOLUME]`(0..256)。
    pub fn movie_audio_set_volume(&mut self, volume: i64) {
        self.movie.get_mut().set_volume(volume);
    }

    /// `MOVIE[PLAY]`:0 停止消费(保留队列),1 继续。
    pub fn movie_audio_set_playing(&mut self, playing: bool) {
        self.movie.get_mut().set_playing(playing);
    }

    /// `MOVIEEND`/换片:清空队列与格式。
    pub fn movie_audio_clear(&mut self) {
        self.movie.get_mut().clear();
    }

    /// 影片音频统计(诊断/测试)。
    #[must_use]
    pub fn movie_audio_stats(&self) -> crate::movie::MovieAudioStats {
        self.movie.borrow().stats()
    }

    /// 待消费的影片音频帧数(诊断)。
    #[must_use]
    pub fn movie_audio_queued_frames(&self) -> usize {
        self.movie.borrow().queued_frames()
    }

    /// 影片环剩余可写源帧数(引擎用它限制一次 `take_audio` 的量,
    /// 避免环满后丢最旧样本导致可听时钟前跳)。
    #[must_use]
    pub fn movie_audio_free_frames(&self) -> usize {
        self.movie.borrow().free_frames()
    }

    /// 影片环读头的可听源 PTS(秒);`None` = 无影片音频/未记录 PTS。
    #[must_use]
    pub fn movie_audio_audible_pts(&self) -> Option<f64> {
        self.movie.borrow().audible_pts()
    }

    /// 影片音频的 `(源采样率, 设备输出采样率)`(任一为 0 = 尚无该侧信息)。
    ///
    /// 引擎用它打「源 ↔ 设备」对照行:两者不等即在重采样,是「同一部片
    /// 有些人有声音、有些人没有」的头号嫌疑(issue #5:48000 源 / 44100
    /// 设备,而两端此前从不出现在同一行日志里)。
    #[must_use]
    pub fn movie_audio_rates(&self) -> (u32, u32) {
        let movie = self.movie.borrow();
        (movie.rate(), movie.out_rate())
    }

    /// 取走自上次调用以来的解码增量(逐帧记账)。
    pub fn take_decode_stats(&mut self) -> DecodeStats {
        let (decode_us, decoded_frames, seeks, seek_us, slow_seeks, underruns, decode_errors) =
            self.stream_counters.take();
        let stats = DecodeStats {
            full_decodes: self.full_decodes,
            decode_us,
            tick_decode_us: self.tick_decode_us,
            decoded_frames,
            seeks,
            seek_us,
            slow_seeks,
            underruns,
            decode_errors,
        };
        self.full_decodes = 0;
        self.tick_decode_us = 0;
        stats
    }

    /// PCM 缓存命中次数(WAVE/ACM 整段装载;诊断用)。
    pub fn pcm_cache_hits(&self) -> u64 {
        self.pcm_cache_hits
    }

    pub fn set_frame(&mut self, frame: u64) {
        self.frame = frame;
    }

    pub fn layers_len(&self) -> usize {
        self.layers.len()
    }

    /// 当前是否有需要持续混音的声音(可听层或正在播放的影片音频)。
    ///
    /// 交付层(如 Android 环形缓冲)在空闲时据此跳过预渲染,避免把静音
    /// 提前塞满缓冲导致新声音被排队延后。
    #[must_use]
    pub fn has_active_audio(&self) -> bool {
        self.layers
            .values()
            .any(|layer| layer.state.audible() && !layer.paused)
            || self.movie.borrow().is_playing()
    }

    pub fn layer(&self, id: &[u8]) -> Option<&Layer> {
        let key = crate::path::normalize(id)?.key;
        self.layers.get(&key)
    }

    pub(crate) fn layers_iter(&self) -> impl Iterator<Item = (&Vec<u8>, &Layer)> {
        self.layers.iter()
    }

    /// 当前所有层的只读快照（按 ID 排序，确定性）。
    pub fn snapshot(&self) -> Vec<SoundSnapshot> {
        self.layers
            .iter()
            .map(|(id, l)| SoundSnapshot {
                id: id.clone(),
                file: l.file_arg.clone(),
                state: l.state,
                time_ms: l.position_ms,
                total_ms: l.total_ms,
                loop_setting: l.loop_setting,
                loop_count: l.loop_count,
                volume: l.volume_current,
                effective_volume: self.effective_for_key(id),
                pan: l.pan,
                pitch: l.pitch,
                enabled: l.enabled,
                paused: l.paused,
                container: l.container,
            })
            .collect()
    }

    /// 有效音量（官方 `FUN_00424dfc`）：自身 `(E==1) × VOLUME`，再逐级乘
    /// 祖先的**有效**音量并 `>> 8`（每级截断，不是一次性浮点积）。
    ///
    /// 祖先链止于根层 `S0`（它的父节点是名字为空的表头，不参与折叠）。
    /// `SOUND[ID=":/S0/" VOLUME=v]` 改的是根层自身，所以主音量滑杆经
    /// 这里乘进每一条声音（台账 N0-14）。
    pub fn effective_for_key(&self, key: &[u8]) -> i64 {
        // 从根到叶按 `/` 前缀走一遍（无分配：音频回调每块都会调用）。
        let mut acc: Option<i64> = None;
        let mut start = 0usize;
        loop {
            let next = key[start..]
                .iter()
                .position(|&b| b == b'/')
                .map(|p| start + p);
            let end = next.unwrap_or(key.len());
            if let Some(layer) = self.layers.get(&key[..end]) {
                let own = if layer.enabled {
                    layer.volume_current.clamp(0, 256)
                } else {
                    0
                };
                acc = Some(match acc {
                    None => own,
                    Some(parent) => (own * parent) >> 8,
                });
            }
            match next {
                Some(pos) => start = pos + 1,
                None => break,
            }
        }
        acc.unwrap_or(0)
    }

    /// 按脚本 ID 取有效音量（测试/诊断用；内部路径用 [`Self::effective_for_key`]）。
    pub fn effective_volume(&self, id: &[u8]) -> i64 {
        match crate::path::normalize(id) {
            Some(n) => self.effective_for_key(&n.key),
            None => 0,
        }
    }

    /// `SOUNDEND`：官方处理体 `0x44f308` 只把目标层（或带 `/` 结尾时整棵
    /// 子树）入队 type 0xe，**不删除节点**。
    ///
    /// - 单个：`0x44f3e8` → type 0xe（`0x4253b8`）：state==0 时无操作；
    ///   否则清文件名 `+0x000`、停播、释放缓冲、清 START/RESTART、
    ///   state=0；**保留** `+0x105/+0x107/+0x120/+0x118/PAN/PITCH/LOOP/
    ///   LOOPCOUNT`（`SOUNDINFO[EXIST]` 仍为 1，TIME 保留最后位置）。
    /// - 带 `/` 结尾：`0x44f388` → `0x44f3a4` 递归停止所有**叶子**后代，
    ///   中间容器保留，最后再释放目标自身。
    pub fn apply_soundend(&mut self, id: &[u8]) -> bool {
        let Some(norm) = crate::path::normalize(id) else {
            self.report(error::recoverable(
                code::LAYER_INVALID_ID,
                "SOUNDEND[ID] 含空格且含路径字符:官方规范化返回 -1,命令不应用".to_string(),
            ));
            return false;
        };
        // 官方只查不建：层不存在时 SOUNDEND 是 no-op（`0x44f369` je）。
        if !self.layers.contains_key(&norm.key) {
            return false;
        }
        if norm.trailing_slash {
            let mut prefix = norm.key.clone();
            prefix.push(b'/');
            let mut leaves: Vec<Vec<u8>> = self
                .layers
                .iter()
                .filter(|(k, l)| !l.container && k.starts_with(&prefix))
                .map(|(k, _)| k.clone())
                .collect();
            leaves.push(norm.key.clone());
            for key in leaves {
                release_layer(&mut self.layers, &key);
            }
        } else {
            release_layer(&mut self.layers, &norm.key);
        }
        true
    }

    /// 父节点是否已存在（官方建节点前 `FUN_00461328` 逐段解析；顶层节点
    /// 挂在名字为空的表头下，恒存在）。
    fn parent_exists(&self, key: &[u8]) -> bool {
        match key.iter().rposition(|&b| b == b'/') {
            Some(pos) => self.layers.contains_key(&key[..pos]),
            None => true,
        }
    }

    pub fn report_unimplemented(&mut self, command: &str) {
        self.report(error::unimplemented(
            code::COMMAND_UNIMPLEMENTED,
            format!("{command}: 声音域命令未取证/未实现(未知命令;MIDI 族/CDDA 走官方空桩对齐,不经此路)"),
        ));
    }

    pub fn report_arg_type(&mut self, name: &str, value: &Value) {
        self.report(error::recoverable(
            code::ARG_TYPE,
            format!("SOUND 参数 {name} 类型不符: {value:?}"),
        ));
    }

    pub fn take_diags(&mut self) -> Vec<Diag> {
        std::mem::take(&mut self.diags)
    }

    pub fn diags(&self) -> &[Diag] {
        &self.diags
    }

    fn report(&mut self, d: Diag) {
        if self.diags.len() >= DIAG_CAP {
            let batch = (DIAG_CAP / 4).max(1);
            self.diags.drain(..batch);
            self.diags.push(error::info(
                code::LOG_TRUNCATED,
                format!("声音诊断超过 {DIAG_CAP} 条，丢弃最旧 {batch} 条"),
            ));
        }
        self.diags.push(error::at_command(d, self.frame, "SOUND"));
    }

    /// 注入帧时钟（毫秒，绝对时刻）。只按**差值**推进；同一时刻无副作用。
    pub fn advance(&mut self, now_ms: u32) {
        let now = i64::from(now_ms);
        if now < self.clock_ms {
            // 32 位时钟回绕/重启：按无推进处理，等待下一帧。
            self.clock_ms = now;
            return;
        }
        let delta = now - self.clock_ms;
        self.clock_ms = now;
        if self.external_clock {
            // 设备回调是时钟:位置由回调推进,但预解码仍在 VM tick 做,
            // 让回调只拷贝已解窗口(官方环由引擎侧填充的同构)。
            self.prefetch_layers();
            self.drain_stream_errors();
            return;
        }
        self.advance_delta(delta);
        self.prefetch_layers();
        self.drain_stream_errors();
    }

    /// 设备回调/环形缓冲用:按实际渲染的输出帧数推进播放头。
    ///
    /// 与 [`SoundState::advance_delta`] 同一套换行/淡变规则,但时间单位是
    /// 输出帧而不是整数毫秒 —— 块边界不丢相位,长期不漂移。
    pub fn advance_samples(&mut self, frames: usize, out_rate: u32) {
        if frames == 0 || out_rate == 0 {
            return;
        }
        let delta_ms = frames as f64 * 1000.0 / f64::from(out_rate);
        for layer in self.layers.values_mut() {
            advance_layer(layer, delta_ms);
        }
    }

    /// 设备回调入口:渲染一个输出块,并按**实际帧数**推进播放头。
    ///
    /// 这是音频线程唯一的写入口;渲染与推进在同一把锁内完成,
    /// 不会出现“块渲染了但位置没走/位置走了但块没渲染”的漂移。
    pub fn render_and_advance(&mut self, out: &mut [f32], out_rate: u32, channels: usize) {
        // 硬实时路径:**绝不解码**(解码在音频回调里会超时 ⇒ 欠载 ⇒ 爆音)。
        // 窗口没准备好就静音,由 tick 侧 `prefetch` 补齐。
        self.render_with(out, out_rate, channels, false);
        if channels > 0 {
            self.advance_samples(out.len() / channels, out_rate);
        }
    }

    /// 切换为外部时钟(设备回调驱动位置);`advance(now_ms)` 只更新时钟。
    pub fn set_external_clock(&mut self, on: bool) {
        self.external_clock = on;
    }

    pub fn external_clock(&self) -> bool {
        self.external_clock
    }

    /// 按毫秒差值推进（单测/离线回放；与 [`SoundState::advance`] 同语义）。
    pub fn advance_ms(&mut self, delta_ms: u32) {
        self.clock_ms = self.clock_ms.saturating_add(i64::from(delta_ms));
        self.advance_delta(i64::from(delta_ms));
        self.prefetch_layers();
        self.drain_stream_errors();
    }

    fn advance_delta(&mut self, delta: i64) {
        if delta <= 0 {
            return;
        }
        for layer in self.layers.values_mut() {
            advance_layer(layer, delta as f64);
        }
    }

    /// 应用一条 `SOUND` 命令。
    pub fn apply_sound(&mut self, cmd: &SoundCommand) {
        // ID 先过官方 `FUN_004141e4`（前缀 `S0`、`:/` 绝对写法、`//`/`./`/
        // `../` 折叠）。慢路径的空格检查失败 ⇒ 官方返回 -1、整条命令不应用。
        // `SPEED`（槽 13）官方静默忽略 ⇒ 这里同样不产生任何诊断。
        let Some(norm) = crate::path::normalize(&cmd.id) else {
            self.report(error::recoverable(
                code::LAYER_INVALID_ID,
                format!(
                    "SOUND[ID] 含空格且含路径字符:官方规范化返回 -1,整条命令不应用({})",
                    display(&cmd.id)
                ),
            ));
            return;
        };
        let key = norm.key;
        // `FILE` 存在性:字符串值本身也说明参数在场(兼容只填 `file` 的
        // 构造方);`file_present` 额外覆盖"参数在但值类型不符"的边角。
        let file_present = cmd.file_present || cmd.file.is_some();
        // 节点创建规则（官方 `0x44ef31..0x44f245`）：
        // - 带 FILE 且 ID 不以 `/` 结尾 ⇒ 建**叶子**（`+0x30=0`）；
        // - 不带 FILE 且 ID 以 `/` 结尾 ⇒ 建**容器**（`+0x30=1`）；
        // - 带 FILE 且以 `/` 结尾 ⇒ 错误 0x18bac，命令不应用；
        // - 其余（层不存在、无 FILE、无末尾 `/`）⇒ 直接丢弃，不建节点。
        // 父链必须已存在（`FUN_00461328` 逐段查找，缺段即失败）；
        // 频道容器由脚本 `es.SND.INIT` 的 `SOUND[ID="BGM/" …]` 预先建出。
        let mut layer = match self.layers.remove(&key) {
            Some(layer) => layer,
            None => {
                let create = match (file_present, norm.trailing_slash) {
                    (true, false) => Some(false),
                    (false, true) => Some(true),
                    (true, true) => {
                        self.report(error::recoverable(
                            code::LAYER_INVALID_ID,
                            format!(
                                "SOUND[ID] 以 `/` 结尾且带 FILE:官方返回错误(0x18bac),命令不应用({})",
                                display(&cmd.id)
                            ),
                        ));
                        return;
                    }
                    (false, false) => None,
                };
                let Some(container) = create else {
                    // 官方 lookup 失败后既不建叶子也不建容器 ⇒ 整条命令
                    // 不应用（0x44ef45 直接 return 0）。
                    return;
                };
                if !self.parent_exists(&key) {
                    self.report(error::recoverable(
                        code::LAYER_MISSING,
                        format!(
                            "SOUND[ID] 的父层不存在:官方不补建中间节点(0x18786),命令不应用({})",
                            display(&cmd.id)
                        ),
                    ));
                    return;
                }
                if container {
                    Layer::container()
                } else {
                    Layer::new()
                }
            }
        };

        // 1) FILE：装载 + 解码（引擎在参数写回前完成文件装入）。
        //
        // **同文件快速路径**:`SOUND[ID=… FILE=…]` 在演出里常被逐帧重复下发
        // (同一 BGM/SE 参数不变)。旧实现每次都重新 `loader.load()` 整读
        // 音频流 + `meta::probe` 解析容器头,真机实测单次 **2.8~3.4ms**
        // (60 帧内 12 次 = 33ms),是帧时间最大的单项。
        //
        // 跳过条件严格限定为「FILE 参数逐字节相同 **且** 已有解码流」:
        // 此时重新读盘得到的字节与已持有的完全一致,解析结果也相同。
        // 引擎 type 1 的状态重置(`reset_for_load`)仍然执行 —— 下面的
        // PLAY/VOLUME/START 等参数照常生效,可观察行为不变。
        // **必须同时满足「解码流仍在」**:`SOUNDEND`/装载失败会把
        // `stream` 置 None(`+0x000` 释放),此时复用等于不出声 —— 那是
        // 行为改变,不是优化。仅当流对象还活着时,重读得到的内容才与
        // 已持有的等价。
        let same_file_reuse = cmd.file.as_ref().is_some_and(|file| {
            layer.file_arg == *file
                && !layer.resolved.is_empty()
                && layer.meta.is_some()
                && layer.stream.borrow().is_some()
        });
        if let Some(file) = &cmd.file {
            if same_file_reuse {
                reset_for_load(&mut layer);
            } else if self.load_file(&mut layer, file) == LoadOutcome::NotFound {
                // 引擎 `FUN_0040c9b4()==1` 时 SOUND 处理体直接 return 0，
                // 同一命令里的 PLAY/VOLUME/START 等参数都不应用。
                self.layers.insert(key, layer);
                return;
            }
        }
        // 2) E
        if let Some(e) = cmd.e {
            layer.enabled = e != 0;
        }
        // 3) VOLUME
        if let Some(v) = cmd.volume {
            if !(0..=256).contains(&v) {
                self.report(error::recoverable(
                    code::ARG_RANGE,
                    format!("SOUND[VOLUME={v}] 越界(0..256)，按引擎语义钳制"),
                ));
            }
            let target = v.clamp(0, 256);
            layer.volume_target = target;
            if cmd.play.is_some() {
                // 有 PLAY：引擎 type 6 只写目标（`+0x150`；旧目标→`+0x154`），
                // 当前音量由 PLAY 的 FADE 决定（REA `0x425164`）。
                layer.fade_ms = cmd.fade.unwrap_or(0).max(0);
            } else {
                // 无 PLAY：引擎 type 5 立即写 `+0x148/+0x154/+0x150` 并 SetVolume
                // （REA `0x42511c`）；正在进行的淡入被目标覆盖后收敛（state 2→3）。
                layer.volume_current = target;
                if layer.state == PlayState::Playing {
                    layer.state = PlayState::Steady;
                    layer.fade = Fade::none();
                } else if layer.state != PlayState::FadingOut {
                    // 淡出中（state 4）引擎不改状态，淡出仍会走完并停止。
                    layer.fade = Fade::none();
                }
            }
        }
        // 4) PAN / PITCH：引擎越界回 256（REA 0x424fbc / 0x423614）。
        if let Some(p) = cmd.pan {
            if !(0..=512).contains(&p) {
                self.report(error::recoverable(
                    code::ARG_RANGE,
                    format!("SOUND[PAN={p}] 越界(0..512)，引擎回默认 256"),
                ));
                layer.pan = 256;
            } else {
                layer.pan = p;
            }
        }
        if let Some(p) = cmd.pitch {
            if !(0..=512).contains(&p) {
                self.report(error::recoverable(
                    code::ARG_RANGE,
                    format!("SOUND[PITCH={p}] 越界(0..512)，引擎回默认 256"),
                ));
                layer.pitch = 256;
            } else {
                layer.pitch = p;
            }
        }
        // 5) LOOP
        if let Some(l) = cmd.loop_ {
            if l < 0 {
                self.report(error::recoverable(
                    code::ARG_RANGE,
                    format!("SOUND[LOOP={l}] <0；引擎未取证，按 0(无限)处理"),
                ));
                layer.loop_setting = 0;
            } else {
                layer.loop_setting = l;
            }
            layer.loop_count = 0;
        }
        // 6) START / RESTART / END
        // 引擎写回规则（REA `0x4251d8/0x425238/0x425298`）：
        // START/RESTART: 负值原样保留（延迟播放）；>= total 写 0；否则原值。
        // END: <= total 原样；> total 写 total。
        // 三者都只写字段，**不移动**当前位置 `+0x118`（TIME 不变）。
        // 负值的延迟排程发生在 PLAY/循环边界的 seek 时刻
        // （`0x423f9c/0x424424` 把 `|param|*bps/1000` 累加进 `+0x190/+0x194`）。
        if let Some(s) = cmd.start {
            layer.start_ms = normalize_start(s, layer.total_ms);
        }
        if let Some(r) = cmd.restart {
            layer.restart_ms = normalize_start(r, layer.total_ms);
        }
        if let Some(e) = cmd.end {
            layer.end_ms = if e > layer.total_ms {
                layer.total_ms
            } else {
                e
            };
        }
        // 7) PLAY（FADE 只在这里生效）
        if let Some(play) = cmd.play {
            let fade = cmd.fade.unwrap_or(0).max(0);
            layer.fade_ms = fade;
            if play != 0 {
                start_play(&mut layer, fade);
            } else {
                stop_play(&mut layer, fade);
            }
        }
        // 8) PAUSE：引擎在 PLAY 之后检查（`0x684163` 先于 `0x684164`）；
        // PLAY 不会清 `+0x109`，暂停只由 `PAUSE=0` 解除。
        if let Some(p) = cmd.pause {
            layer.paused = p != 0;
        }

        if cmd.file.is_some() && cmd.play.is_none() && layer.stream.borrow().is_some() {
            // 手册例 8：SOUND[FILE=] 只装载，不自动播放。
            // 装载/解码失败时保持 Stopped（没有可播放数据）。
            layer.state = PlayState::Loaded;
        }
        let should_prefetch = layer.state.audible() && !layer.paused;
        let position = layer.position_ms;
        // 命令时刻就填解码窗口:否则要等下一个 tick(最多 16ms),而音频回调
        // 每 2.9ms 就消费一块 —— 启动/首播必然先欠载一段(实测"刚开始
        // 爆音最严重")。
        //
        // 先在局部层上预取,再 move key + layer 进表:省掉一次 `key` 克隆
        // 与一次表查找。两步都在命令处理内同步完成,外部观察不到顺序差
        // (预取只写该层自己的解码窗口)。
        if should_prefetch {
            self.tick_decode_us = self
                .tick_decode_us
                .saturating_add(prefetch_stream(&layer, position));
        }
        self.layers.insert(key, layer);
    }

    /// 装载。返回“文件解析是否成功”（不代表解码成功）。
    ///
    /// 引擎 `FUN_0040c9b4` 返回 1（无候选文件）时，SOUND 处理体直接
    /// `return 0`，后续参数（PLAY/VOLUME/…）全部不应用；返回 0 时才入队
    /// type 1 并等待完成，解码失败也会继续应用参数。
    fn load_file(&mut self, layer: &mut Layer, file: &[u8]) -> LoadOutcome {
        // REA `0x40c9b4`（mode 1）：
        // 1. `0x45f348` 把整条文件名 ASCII 小写；
        // 2. 尾部已是 `.wav`/`.ogg`（`0x8079dc/0x8079e4`）则原样使用；
        // 3. 否则依次追加 `.ogg`、`.wav` 探测；
        // 4. 最终候选名被复制进声音对象 `+0x000`，即 `SOUNDINFO[FILE]` 来源。
        //
        // 候选名构造(小写归一 + 最多 3 个候选)只在**未命中缓存**时做:
        // 菜单帧同一批 FILE 逐帧重复,而这一步是每条 SOUND 的固定成本
        // (实测单条 17~86µs,主要是压缩条目探测)。"未找到"诊断里的候选名
        // 用同一函数重算,文案逐字节不变。
        let cached = self.resolve_cache.get(file).cloned();
        let mut found: Option<(Vec<u8>, Vec<u8>)> = None;
        let mut probed: Option<Vec<Vec<u8>>> = None;
        let mut probe = false;
        match cached {
            Some(Some(name)) => {
                self.resolve_cache_hits = self.resolve_cache_hits.saturating_add(1);
                match self.loader.load(&name) {
                    Ok(Some(bytes)) => found = Some((name, bytes)),
                    _ => {
                        // 缓存里的名字这次读不出来(数据目录被外部改动/文件
                        // 被替换):清掉过期缓存项,按未命中重新走完整候选
                        // 探测(旧实现同样会落到探测路径,不静默改用过期
                        // 内容)。
                        self.resolve_cache.remove(file);
                        probe = true;
                    }
                }
            }
            Some(None) => {
                // 已确认全不中:直接走「未找到」路径,不重复探测。
                self.resolve_cache_hits = self.resolve_cache_hits.saturating_add(1);
            }
            None => probe = true,
        }
        if probe {
            let candidates = load_candidates(file, self.probe_opus);
            for name in &candidates {
                match self.loader.load(name) {
                    Ok(Some(bytes)) => {
                        found = Some((name.clone(), bytes));
                        break;
                    }
                    Ok(None) => {}
                    Err(d) => {
                        self.report(d);
                    }
                }
            }
            // 上限只防脚本里 FILE 取无限变体;缓存清空只影响性能,
            // 不改变下次探测的结果(数据目录在本进程内不变)。
            if self.resolve_cache.len() >= RESOLVE_CACHE_CAP {
                self.resolve_cache.clear();
            }
            self.resolve_cache
                .insert(file.to_vec(), found.as_ref().map(|(name, _)| name.clone()));
            probed = Some(candidates);
        }
        let Some((resolved, bytes)) = found else {
            let candidates = probed.unwrap_or_else(|| load_candidates(file, self.probe_opus));
            // 无候选文件：引擎先执行过 type 0xe（仅当 state != 0）：
            // 清 `+0x000`、Stop、释放 PCM/缓冲、清 START/RESTART、state=0；
            // **保留** `+0x105/+0x107/+0x120/+0x118/PAN/PITCH/LOOP/LOOPCOUNT`。
            // 若本来 state==0，则连这一步也没有，原状态完全不变。
            if layer.state != PlayState::Stopped {
                layer.file_arg.clear();
                layer.resolved.clear();
                layer.stream.replace(None);
                layer.start_ms = 0;
                layer.restart_ms = 0;
                layer.fade = Fade::none();
                layer.state = PlayState::Stopped;
            }
            // 诊断必须带上**归一化后真正尝试的候选名**:脚本里的原始参数与
            // 实际查找键可能不同(小写归一/扩展名探测),只打原始参数会让
            // “名字被改写”与“文件确实不存在”看起来一模一样。
            //
            // 级别 = Verbose:官方 `FUN_0040c9b4()==1`(无候选文件)时
            // SOUND 处理体直接 `return 0`,不报错、不弹窗(sound-ledger
            // N0-8)。v555 商业包存在「脚本请求但包内确实没有」的 SE
            // (sysse/sysse/sse02、`<v555-2>` 的 SYSSE/SSE01-06),WARN 会把官方
            // 静默路径打成每次启动十几条;默认 info 档不再显示。
            let tried = candidates
                .iter()
                .map(|candidate| display(candidate))
                .collect::<Vec<_>>()
                .join(", ");
            self.report(error::verbose(
                code::FILE_MISSING,
                format!("SOUND 文件未找到: {}（已尝试: {tried}）", display(file)),
            ));
            return LoadOutcome::NotFound;
        };
        // 换文件:释放旧流(解码窗口随 RefCell 回收)。
        let prev = (layer.meta.clone(), layer.total_ms);
        // 引擎 type 1（`0x424614`）在装载前重置：PAN/PITCH 回 256、
        // START/RESTART/END/位置清零；E/VOLUME/LOOP/LOOPCOUNT 保留。
        reset_for_load(layer);
        layer.stream.replace(None);
        layer.file_arg = resolved.clone();
        layer.resolved = resolved.clone();

        // 头部元数据(不整段解码)。OGG 走官方架构:ov_open + ov_time_total
        // 的等价物,只解析容器头与 granule(0.495 `0x422ab0` → `0x4806c5`,
        // 随后 `0x422c65` 只建 0.5s DirectSound 环,不解码)。
        let load_started = std::time::Instant::now();
        let probe = meta::probe(&resolved, &bytes);
        match probe {
            Ok(header) if header.codec == Codec::Ogg && header.is_exact() => {
                let stream = Stream::ogg(
                    resolved,
                    bytes,
                    &header,
                    Arc::clone(&self.stream_counters),
                );
                // 头部探测 + ov_open 等价物是 tick 内的装载成本(官方同样在
                // SOUND 命令里做);记进 tick 账单,不与「解码」混为一谈。
                self.tick_decode_us = self.tick_decode_us.saturating_add(
                    u64::try_from(load_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                );
                match stream {
                    Ok(stream) => install_stream(layer, stream),
                    Err(diag) => {
                        fail_load(layer, prev);
                        self.report(diag);
                    }
                }
            }
            Ok(_) => {
                self.tick_decode_us = self.tick_decode_us.saturating_add(
                    u64::try_from(load_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                );
                // WAVE PCM / ACM:官方 mmio 直读 / 一次 ACM 转换(REA
                // `0x422e04`),整段样本在手;旧路径逐样本一致。
                self.decode_whole(layer, resolved, bytes, prev);
            }
            Err(diag) => {
                self.tick_decode_us = self.tick_decode_us.saturating_add(
                    u64::try_from(load_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                );
                fail_load(layer, prev);
                self.report(diag);
            }
        }
        LoadOutcome::Loaded
    }

    /// WAVE/ACM 整段装载(缓存命中零拷贝;miss 时一次 decode)。
    fn decode_whole(
        &mut self,
        layer: &mut Layer,
        key: Vec<u8>,
        bytes: Vec<u8>,
        prev: (Option<SoundMeta>, i64),
    ) {
        if let Some(hit) = self.pcm_cache.get(&key) {
            let pcm = Arc::clone(hit);
            self.pcm_cache_hits = self.pcm_cache_hits.saturating_add(1);
            install_stream(
                layer,
                Stream::pcm(key, pcm, Arc::clone(&self.stream_counters)),
            );
            return;
        }
        let started = std::time::Instant::now();
        match decode(&key, &bytes) {
            Ok(pcm) => {
                let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.stream_counters.add_us_direct(us);
                self.tick_decode_us = self.tick_decode_us.saturating_add(us);
                self.full_decodes = self.full_decodes.saturating_add(1);
                let pcm = Arc::new(pcm);
                self.cache_put(key.clone(), Arc::clone(&pcm));
                install_stream(
                    layer,
                    Stream::pcm(key, pcm, Arc::clone(&self.stream_counters)),
                );
            }
            Err(diag) => {
                let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.stream_counters.add_us_direct(us);
                self.tick_decode_us = self.tick_decode_us.saturating_add(us);
                self.full_decodes = self.full_decodes.saturating_add(1);
                fail_load(layer, prev);
                self.report(diag);
            }
        }
    }

    /// PCM 缓存写入(WAVE/ACM;超出上限时按归一键字典序淘汰)。
    ///
    /// 注:淘汰序是 **key 的字节字典序**,不是"最旧"(BTreeMap 没有插入序);
    /// 这只是内部缓存,淘汰谁不影响任何可观察输出。
    fn cache_put(&mut self, key: Vec<u8>, pcm: Arc<Pcm>) {
        let bytes_len = pcm.samples.len() * std::mem::size_of::<i16>();
        if let Some(old) = self.pcm_cache.remove(&key) {
            self.pcm_cache_bytes = self
                .pcm_cache_bytes
                .saturating_sub(old.samples.len() * std::mem::size_of::<i16>());
        }
        if bytes_len > PCM_CACHE_CAP {
            return;
        }
        while self.pcm_cache_bytes + bytes_len > PCM_CACHE_CAP {
            // `pop_first` 直接移除并交出条目,不再 `keys().next().cloned()`
            // 复制一份 key 再二次查找。
            let Some((_, old)) = self.pcm_cache.pop_first() else {
                break;
            };
            self.pcm_cache_bytes = self
                .pcm_cache_bytes
                .saturating_sub(old.samples.len() * std::mem::size_of::<i16>());
        }
        self.pcm_cache_bytes += bytes_len;
        self.pcm_cache.insert(key, pcm);
    }

    /// tick 侧预解码:给每个可听层保留 [`LEAD_MS`](官方 0.5s 环)的已解码
    /// 窗口,正常播放时音频回调不再解码。返回本 tick 的预取耗时(微秒)。
    /// 累计被硬削波的样本数(诊断:非零 = 增益结构问题,听感是爆音)。
    #[must_use]
    /// 开始抓取混音输出(最多 `samples` 个交错样本;诊断爆音用)。
    pub fn start_debug_capture(&self, samples: usize) {
        if let Ok(mut slot) = self.debug_capture.lock() {
            *slot = Some(Vec::with_capacity(samples.min(1 << 22)));
            // 槽先就位再开门:回调看到 true 时一定拿得到新缓冲(拿不到也只
            // 是少抓一块,不会误抓旧数据)。
            self.capture_active
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// 取走抓到的样本(未抓取时 `None`)。
    #[must_use]
    pub fn take_debug_capture(&self) -> Option<Vec<f32>> {
        let taken = match self.debug_capture.lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => None,
        };
        // 无论槽是否可用都关门:否则 poisoned 路径会让回调永久多锁一次。
        self.capture_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        taken
    }

    pub fn clipped_samples(&self) -> u64 {
        self.clipped_samples.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 硬实时路径「源未就绪 ⇒ 整块静音」的累计样本数。
    ///
    /// 正常播放恒为 0;持续增长说明预取跟不上播放头(窗口缺口),
    /// 听感是块边界的断续/爆音,与设备侧断供应分开判断。
    pub fn rt_silence_samples(&self) -> u64 {
        self.rt_silence_samples
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 硬实时路径逐帧落到窗口外而跳过的累计样本数。
    pub fn rt_miss_samples(&self) -> u64 {
        self.rt_miss_samples
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 立即补齐所有可听层的解码窗口(tick 线程调用)。
    ///
    /// 设备回调只读窗口不解码,所以**必须在渲染前**由这里把数据准备好。
    /// 公开给宿主/测试复现真实循环(tick 预取 → 回调消费)。
    pub fn prefetch_now(&mut self) {
        self.prefetch_layers();
    }

    fn prefetch_layers(&mut self) {
        let started = std::time::Instant::now();
        for layer in self.layers.values() {
            if !layer.state.audible() || layer.paused {
                continue;
            }
            if let Some(stream) = layer.stream.borrow_mut().as_mut() {
                stream.prefetch(layer.position_ms, LEAD_MS);
            }
        }
        let us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.tick_decode_us = self.tick_decode_us.saturating_add(us);
    }

    /// 把流内错误转成 Diag,并按装载失败同型收口(解码失败必须回到诊断,
    /// 不静默;层停止、流释放、元数据/TOTALTIME 保留旧值)。
    fn drain_stream_errors(&mut self) {
        let mut errors = Vec::new();
        for layer in self.layers.values_mut() {
            let mut note = None;
            let error = match layer.stream.get_mut().as_mut() {
                Some(stream) => {
                    note = stream.take_underrun_note();
                    stream.take_error()
                }
                None => None,
            };
            if let Some(note) = note {
                errors.push(error::info(
                    code::STREAM_UNDERRUN,
                    format!("声音窗口欠载(按需解码未覆盖播放光标):{note}"),
                ));
            }
            if let Some(diag) = error {
                layer.stream.replace(None);
                layer.end_ms = 0;
                layer.set_position(0);
                layer.state = PlayState::Stopped;
                errors.push(diag);
            }
        }
        for diag in errors {
            self.report(diag);
        }
    }

    /// SOUNDINFO 查询。返回写回 `LET` 的值；未取证字段返回错误。
    ///
    /// 多字段同调（REA `0x44f4bc` 原始汇编）：
    /// - 前 7 个字段 `EXIST..PITCH` 各带独立 `ret`，按固定顺序**首个命中即返回**，
    ///   后续字段不再写；
    /// - 若这 7 个都不在请求里，`FILETYPE/FILE/START/.../CODEC` 连续执行，
    ///   全部写同一个 LET，**最后者胜出**。
    pub fn query(&mut self, id: &[u8], fields: &[QueryField]) -> Result<Value, Diag> {
        if fields.is_empty() {
            return Err(error::recoverable(
                code::ARG_MISSING,
                "SOUNDINFO 缺查询字段",
            ));
        }
        // 请求字段集用固定 22 位位集表示(位号 = 引擎检查顺序):去重、
        // 排序与短路字段选择都不再分配/排序临时 Vec。`order()` 对每个
        // 变体唯一,位集与"排序后去重"逐项等价。
        let mut requested = [false; QUERY_FIELDS_IN_ORDER.len()];
        for field in fields {
            requested[usize::from(field.order())] = true;
        }
        // EXIST/E/PLAY/PAUSE/VOLUME/PAN/PITCH 是引擎的短路字段:
        // 请求里有任一命中,只执行序最靠前的那个;否则按序全部执行。
        let mut effective = [false; QUERY_FIELDS_IN_ORDER.len()];
        let effective_count;
        if let Some(first) = (0..=6).find(|&index| requested[index]) {
            effective[first] = true;
            effective_count = 1;
        } else {
            effective = requested;
            effective_count = requested.iter().filter(|&&on| on).count();
        }
        if effective_count > 1 {
            self.report(error::info(
                code::QUERY_MULTI,
                "SOUNDINFO 多字段同调（无短路字段）：按引擎检查顺序逐个写 LET，最后者胜出",
            ));
        }
        let has_file = requested[usize::from(QueryField::File.order())];
        // SOUNDINFO 处理体同样先用 `[0x801718]` 前缀规范化（`0x44f500`），
        // 所以脚本写 `BGM/A1`、`BGM/`、`:/S0/BGM/A1` 都落到同一节点。
        let Some(norm) = crate::path::normalize(id) else {
            self.report(error::recoverable(
                code::LAYER_INVALID_ID,
                format!(
                    "SOUNDINFO[ID] 含空格且含路径字符:官方规范化返回 -1({})",
                    display(id)
                ),
            ));
            return Ok(if has_file {
                Value::Str(Vec::new())
            } else {
                Value::Int(0)
            });
        };
        let Some(layer) = self.layers.get(&norm.key) else {
            // 引擎缺层分支：把 LET 写成 0（字符串目标写空串）。
            return Ok(if has_file {
                Value::Str(Vec::new())
            } else {
                Value::Int(0)
            });
        };
        let mut value: Option<Value> = None;
        // DATALEFT/DATARIGHT 在播放光标按需取帧(可能触发一次懒定位);
        // 这部分是 tick 内的真实解码成本,记进 tick 账单。
        let mut query_decode_us = 0u64;
        for (index, &on) in effective.iter().enumerate() {
            if !on {
                continue;
            }
            let field = QUERY_FIELDS_IN_ORDER[index];
            value = Some(match field {
                QueryField::Exist => Value::Int(i64::from(layer.file_type() != FileType::None)),
                QueryField::E => Value::Int(i64::from(layer.enabled)),
                QueryField::Play => Value::Int(i64::from(layer.state.audible())),
                QueryField::Pause => Value::Int(i64::from(layer.paused)),
                QueryField::Volume => Value::Int(layer.volume_current),
                QueryField::Pan => Value::Int(layer.pan),
                QueryField::Pitch => Value::Int(layer.pitch),
                QueryField::FileType => Value::Int(layer.file_type().value()),
                QueryField::File => Value::Str(layer.file_arg.clone()),
                QueryField::Start => Value::Int(layer.start_ms),
                QueryField::Restart => Value::Int(layer.restart_ms),
                QueryField::End => Value::Int(layer.end_ms),
                QueryField::Loop => Value::Int(layer.loop_setting),
                QueryField::LoopCount => Value::Int(layer.loop_count),
                QueryField::Time => Value::Int(layer.position_ms),
                QueryField::TotalTime => Value::Int(layer.total_ms),
                QueryField::Channel => Value::Int(
                    layer
                        .meta
                        .as_ref()
                        .map(|m| i64::from(m.channels))
                        .unwrap_or(0),
                ),
                QueryField::Bit => {
                    Value::Int(layer.meta.as_ref().map(|m| i64::from(m.bits)).unwrap_or(0))
                }
                QueryField::Sampling => Value::Int(
                    layer
                        .meta
                        .as_ref()
                        .map(|m| i64::from(m.sample_rate))
                        .unwrap_or(0),
                ),
                QueryField::DataLeft | QueryField::DataRight => {
                    // REA 0x44fe3c（LEFT）/0x44ff58（RIGHT），逐字节核实
                    // （0x4500a1..0x4500be）：在播放光标处 Lock 一帧
                    // （channels*(bits/8) 字节），缓冲缺失/CHANNEL∉{1,2}/
                    // BIT∉{8,16}/光标不足一帧 ⇒ -1。16-bit 取首个 i16 的
                    // 绝对值（-32768 因回绕仍返回 -32768）；8-bit 取
                    // |byte-0x80|。**DATARIGHT 的官方 16-bit 分支读
                    // `word [ptr+4]`——越过 4 字节锁区 = 下一帧的左声道**，
                    // 不是同帧右声道（官方越界怪癖，1:1 保留）；8-bit 立体声
                    // 读 `ptr[1]`（同帧右采样）；单声道 DATARIGHT = -1。
                    // 手册无此二字段（2026-10-24 政策：手册无页，按 REA 实现
                    // 并标注；终态 fixed(no-manual)，DIV-SND-001）。
                    // 与官方的已知刻度差：8-bit 源在内核已归一化为 i16，
                    // 值域 0..32768 而非官方缓冲字节域 0..128（语料无 8-bit
                    // 音频；16-bit 分支逐位对齐）。光标越过 PCM 末尾时官方
                    // 读 ~1s 环形缓冲的回绕字节（内容不可预测），内核以 -1
                    // 显式化该未知。
                    let (v, us) = pcm_data_sample(layer, field == QueryField::DataRight);
                    query_decode_us = query_decode_us.saturating_add(us);
                    Value::Int(v)
                }
                QueryField::Codec => {
                    Value::Int(layer.meta.as_ref().map(|m| m.codec.value()).unwrap_or(0))
                }
            });
        }
        self.tick_decode_us = self.tick_decode_us.saturating_add(query_decode_us);
        match value {
            Some(v) => Ok(v),
            None => Ok(Value::Int(0)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadOutcome {
    /// 文件名探测全失败（引擎 `FUN_0040c9b4()==1`）。
    NotFound,
    /// 找到文件并进入 type 1（含解码失败）。
    Loaded,
}

/// type 0xe（`0x4253b8`）的释放语义：**只**在 state != 0 时动作，清文件名、
/// 停播、释放解码流、清 START/RESTART、state=0；元数据/TOTALTIME/播放位置/
/// PAN/PITCH/LOOP/LOOPCOUNT/E/VOLUME 全部保留（`SOUNDINFO[EXIST]` 仍为 1）。
fn release_layer(layers: &mut BTreeMap<Vec<u8>, Layer>, key: &[u8]) {
    let Some(layer) = layers.get_mut(key) else {
        return;
    };
    if layer.state == PlayState::Stopped {
        return;
    }
    layer.file_arg.clear();
    layer.resolved.clear();
    layer.stream.replace(None);
    layer.start_ms = 0;
    layer.restart_ms = 0;
    layer.fade = Fade::none();
    layer.state = PlayState::Stopped;
}

fn reset_for_load(layer: &mut Layer) {
    // REA `0x424614`（type 1 load）：装载前重置的字段。
    // 注意 E(`+0x106`)/VOLUME(`+0x148`)/LOOP(`+0x10c`)/LOOPCOUNT(`+0x110`)
    // 不在此处重置；`+0x114`（循环镜像）清零，本实现未建模该镜像。
    layer.pan = 256;
    layer.pitch = 256;
    layer.start_ms = 0;
    layer.restart_ms = 0;
    layer.end_ms = 0;
    layer.set_position(0);
    layer.delay_ms = 0.0;
    layer.fade = Fade::none();
}

/// 安装流式音源(OGG 头部流 / WAVE/ACM 整段)。
///
/// `TOTAL_TIME` 取流的总长:OGG = 官方 `ov_time_total`(最后 page granule),
/// WAVE/ACM = 解码帧数(与旧路径逐值一致)。
fn install_stream(layer: &mut Layer, stream: Stream) {
    layer.meta = Some(SoundMeta {
        file_type: match stream.codec() {
            Codec::Ogg => FileType::Ogg,
            Codec::Wav | Codec::Acm => FileType::Wav,
        },
        codec: stream.codec(),
        channels: stream.channels(),
        bits: stream.bits(),
        sample_rate: stream.sample_rate(),
    });
    layer.total_ms = stream.total_ms();
    layer.end_ms = layer.total_ms;
    layer.set_position(0);
    layer.state = PlayState::Loaded;
    layer.stream.replace(Some(Box::new(stream)));
}

/// 装载失败:名字已写入、流清空;元数据/TOTALTIME 保留旧值(官方 type 1
/// 不重置 `+0x105/+0x107/+0x120`)。
fn fail_load(layer: &mut Layer, prev: (Option<SoundMeta>, i64)) {
    layer.meta = prev.0;
    layer.total_ms = prev.1;
    layer.stream.replace(None);
    layer.end_ms = 0;
    layer.set_position(0);
    layer.state = PlayState::Stopped;
}

fn start_play(layer: &mut Layer, fade_ms: i64) {
    if layer.stream.borrow().is_none() {
        // 有 ID 无 FILE：保持 Stopped；引擎 type 2 在 `*pcVar2==0` 时返回 1。
        return;
    }
    match layer.state {
        PlayState::Stopped | PlayState::Loaded => {
            // 引擎 type 2（`0x424950`）state 0 分支：
            // `if (END <= START) START = 0;` 然后 seek 到 START。
            if layer.end_ms <= layer.start_ms {
                layer.start_ms = 0;
            }
            // seek 时刻的延迟排程（REA `0x423f9c/0x424424`）：负 START 的
            // `|ms|*bps/1000` 进字节累加器、数据填充从字节 0 开始 ⇒ 内核把
            // 起始位置钉在 0 并以静音区间兑现延迟。延迟期间 TIME 冻结在 0、
            // PLAY 保持 1（Likely——`+0x190` 的消费点在混音线程未逐行取证，
            // 动态曲线归 DIV-SND-003 校准）。
            layer.delay_ms = if layer.start_ms < 0 {
                -layer.start_ms as f64
            } else {
                0.0
            };
            layer.set_position(layer.start_ms.max(0).min(layer.total_ms.max(0)));
            // type 2 不写 `+0x110`（LOOPCOUNT 只由循环边界 0x464960 清零）。
            layer.state = PlayState::Playing;
            if fade_ms > 0 {
                layer.volume_current = 0;
                layer.fade = Fade {
                    active: true,
                    start_ms: 0,
                    duration_ms: fade_ms,
                    from: 0,
                    to: layer.volume_target,
                };
            } else {
                layer.volume_current = layer.volume_target;
                layer.fade = Fade::none();
            }
        }
        PlayState::Playing | PlayState::Steady => {
            // 引擎 state 2/3 分支：从当前音量向目标重算淡变。
            if fade_ms > 0 {
                layer.fade = Fade {
                    active: true,
                    start_ms: 0,
                    duration_ms: fade_ms,
                    from: layer.volume_current,
                    to: layer.volume_target,
                };
            } else {
                layer.volume_current = layer.volume_target;
            }
        }
        PlayState::FadingOut => {
            // 引擎 state 4 分支：交换淡变当前/目标后立即停止（`0x424950`）。
            layer.fade = Fade::none();
            layer.state = PlayState::Stopped;
        }
    }
}

fn stop_play(layer: &mut Layer, fade_ms: i64) {
    if !layer.state.audible() {
        return;
    }
    if fade_ms > 0 {
        layer.state = PlayState::FadingOut;
        layer.fade = Fade {
            active: true,
            start_ms: 0,
            duration_ms: fade_ms,
            from: layer.volume_current,
            to: 0,
        };
    } else {
        layer.state = PlayState::Stopped;
        layer.fade = Fade::none();
        layer.delay_ms = 0.0;
        // 引擎淡出完成后把音量字段重置为 0x100（FUN_00423718）。
        layer.volume_current = 256;
        layer.volume_target = 256;
    }
}

fn advance_layer(layer: &mut Layer, delta_ms: f64) {
    if !layer.state.audible() || layer.paused {
        return;
    }
    // 淡变（引擎 FUN_00423718：线性、单位 ms、固定点 1/1024）。
    if layer.fade.active {
        layer.fade.start_ms += delta_ms.round() as i64;
        if layer.fade.start_ms >= layer.fade.duration_ms {
            layer.volume_current = layer.fade.to;
            layer.fade.active = false;
            if layer.state == PlayState::Playing {
                layer.state = PlayState::Steady;
            } else if layer.state == PlayState::FadingOut {
                layer.state = PlayState::Stopped;
                layer.volume_current = 256;
                layer.volume_target = 256;
                layer.fade = Fade::none();
                layer.delay_ms = 0.0;
                return;
            }
        } else {
            let num = (layer.fade.to - layer.fade.from) * layer.fade.start_ms;
            layer.volume_current = layer.fade.from + div_round(num, layer.fade.duration_ms.max(1));
        }
    }

    // 位置推进：PITCH 512=1.5x / 0=0.5x（REA 0x423614）。
    // 延迟窗口（`+0x190/+0x194` 消费）：只烧掉时间，位置/TIME 冻结（Likely）。
    if layer.delay_ms > 0.0 {
        let take = delta_ms.min(layer.delay_ms);
        layer.delay_ms -= take;
        return;
    }
    // 引擎 SetFrequency：base*(pitch+256)/512（0→0.5x, 256→1x, 512→1.5x）。
    let speed = layer.pitch.clamp(0, 512);
    let advance = delta_ms * (speed + 256) as f64 / 512.0;
    layer.playhead_ms += advance;
    layer.position_ms = layer.playhead_ms.round() as i64;

    // END 边界：每个音频块检查一次（与引擎的回调检查同频）。
    if layer.position_ms >= layer.end_ms {
        let next = layer.loop_count.saturating_add(1);
        // 引擎是 `count+1 == LOOP`，不是 `>=`（REA 0x464960）。
        if layer.loop_setting != 0 && next == layer.loop_setting {
            layer.loop_setting = 0;
            layer.loop_count = 0;
            layer.set_position(0);
            // 0x464960 在这条分支调用 FUN_00423940：释放缓冲并清
            // START(+0x128)/RESTART(+0x12c)。
            layer.start_ms = 0;
            layer.restart_ms = 0;
            layer.delay_ms = 0.0;
            layer.state = PlayState::Stopped;
        } else {
            layer.loop_count = next;
            // 负 RESTART 的延迟与 PLAY 起点同型（`0x424424` 累加器分支）：
            // 数据从字节 0 重灌，延迟以静音区间兑现。
            if layer.restart_ms < 0 {
                layer.delay_ms = -layer.restart_ms as f64;
                layer.set_position(0);
            } else {
                layer.delay_ms = 0.0;
                layer.set_position(layer.restart_ms);
            }
        }
    }
}

fn div_round(num: i64, den: i64) -> i64 {
    if den == 0 {
        return 0;
    }
    if num >= 0 {
        (num + den / 2) / den
    } else {
        -((-num + den / 2) / den)
    }
}

/// DATALEFT/DATARIGHT 的帧采样（证据锚点见 `query` 内注释；官方
/// `0x44fe3c/0x44ff58`）。`right` 时复现官方 16-bit `ptr+4`（下一帧左声道）
/// 与 8-bit `ptr[1]`（同帧右采样）分支；单声道/格式不符/越界 ⇒ -1。
fn pcm_data_sample(layer: &Layer, right: bool) -> (i64, u64) {
    let started = std::time::Instant::now();
    let value = pcm_data_sample_inner(layer, right);
    (
        value,
        u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
    )
}

fn pcm_data_sample_inner(layer: &Layer, right: bool) -> i64 {
    let Some(meta) = layer.meta.as_ref() else {
        return -1;
    };
    // 官方守卫读解码器格式字段（`+0x1ba` CHANNEL / `+0x1c6` BIT）。
    if !matches!(meta.channels, 1 | 2) || !matches!(meta.bits, 8 | 16) {
        return -1;
    }
    let mut guard = layer.stream_mut();
    let Some(stream) = guard.as_mut() else {
        return -1;
    };
    let rate = stream.sample_rate() as f64;
    if rate == 0.0 {
        return -1;
    }
    let total = stream.total_frames();
    // 播放光标处的帧号（引擎 `GetCurrentPosition` ⇒ 字节光标；等价换算）。
    let frame = (layer.playhead_ms * rate / 1000.0).floor() as i64;
    if frame < 0 || frame as u64 >= total {
        return -1;
    }
    // 官方以 32 位 abs 后截断回 i16：-32768 因回绕仍返回 -32768。
    let abs16 = |v: i16| -> i64 { i64::from(i32::from(v).wrapping_abs() as i16) };
    if !right {
        return stream.sample(frame as u64, 0).map(abs16).unwrap_or(-1);
    }
    if meta.channels == 1 {
        // 官方：单声道 DATARIGHT = -1。
        return -1;
    }
    if meta.bits == 8 {
        // 8-bit 立体声：官方读同帧第二采样 `ptr[1]`（锁区内）。
        return stream.sample(frame as u64, 1).map(abs16).unwrap_or(-1);
    }
    // 16-bit 立体声：官方读 `word [ptr+4]` = **下一帧的左声道**（锁区外怪癖）。
    let next = frame as u64 + 1;
    if next >= total {
        return -1;
    }
    stream.sample(next, 0).map(abs16).unwrap_or(-1)
}

/// 引擎的文件名归一化（REA `0x45f348`）：ASCII 大写→小写，`\`→`/`。
///
/// **必须按 CP932 字符推进**：双字节字符的尾字节可以落在 ASCII 大写区间
/// （`コ`=`83 52` 的尾字节是 `'R'`、`イ`=`83 43` 的尾字节是 `'C'`），逐字节
/// 折小写会把字符改成别的一个（`83 52 83 67...` → `83 72 83 67...`），包里存在的
/// 资产因此查不到。官方处理体不逐字节改写（同名文件在包内可装载即为证）。
/// 与 `yu_rt::cp932_text` 同一口径 —— `VARACT` 的 `ascii_case` 已踩过同类
/// 事故（厂商 LOGO `cg/ev/サークル.jpg` 被改写导致片头黑屏）。
pub fn normalize_name(file: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(file.len());
    let mut i = 0;
    while i < file.len() {
        let step = yu_rt::cp932_text::char_len_at(file, i);
        if step == 2 {
            out.extend_from_slice(&file[i..i + step]);
            i += step;
            continue;
        }
        let b = file[i];
        out.push(match b {
            b'\\' => b'/',
            b'A'..=b'Z' => b + 0x20,
            other => other,
        });
        i += 1;
    }
    out
}

/// 尾部 ASCII 后缀比较（大小写不敏感）。
///
/// 只看末尾若干字节：`.ogg`/`.wav` 的 `.`(`0x2E`)既不是 CP932 的 lead，
/// 也不在尾字节区间(`0x40..=0x7E`/`0x80..=0xFC`)，所以这 4 个字节必定是
/// 4 个单字节字符，逐字节比较不可能切进双字节字符；不需要（也不能）先把
/// 整串折小写。
fn ends_with_ascii_ci(name: &[u8], suffix: &[u8]) -> bool {
    name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// 引擎扩展名探测序（手册原文 + REA `0x40c9b4`）：
/// 已带 `.ogg`/`.wav` 则原样；否则 `(无扩展名) → .ogg → .wav`。
/// 二进制里的追加串是小写（`0x8079dc/0x8079e4`）。引擎在尾部比较之前已对
/// 整串做过字符级小写归一，因此这里的大小写不敏感与引擎顺序一致（直接调用
/// 本函数也不依赖调用方先归一）。
pub fn probe_names(file: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![file.to_vec()];
    if !(ends_with_ascii_ci(file, b".ogg")
        || ends_with_ascii_ci(file, b".wav")
        || ends_with_ascii_ci(file, b".opus"))
    {
        let mut ogg = file.to_vec();
        ogg.extend_from_slice(b".ogg");
        out.push(ogg);
        let mut wav = file.to_vec();
        wav.extend_from_slice(b".wav");
        out.push(wav);
    }
    out
}

/// 0.500/0.555 商业族的候选序。
///
/// 官方 exe 的两张 12 项扩展名表(`0x1d95e0` / `0x1d9660`)在图像项后分别
/// 是 `.wav .ogg .opus` 与 `.ogg .wav .opus`;0.500 用前者(新表),旧版
/// 只有 `.ogg/.wav`。带 `.opus` 时也识别已显式写 `.opus` 的参数,不再追加。
pub fn probe_names_opus(file: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![file.to_vec()];
    if !(ends_with_ascii_ci(file, b".ogg")
        || ends_with_ascii_ci(file, b".wav")
        || ends_with_ascii_ci(file, b".opus"))
    {
        for ext in [b".wav".as_slice(), b".ogg", b".opus"] {
            let mut name = file.to_vec();
            name.extend_from_slice(ext);
            out.push(name);
        }
    }
    out
}

/// `load_file` 的候选名序列:先按引擎规则归一,再按扩展名探测序展开。
///
/// 命中 `resolve_cache` 时不调用本函数;未找到诊断需要重算同一序列,
/// 保证文案里的"已尝试: …"逐字节一致。
fn load_candidates(file: &[u8], opus: bool) -> Vec<Vec<u8>> {
    let file = normalize_name(file);
    if opus {
        probe_names_opus(&file)
    } else {
        probe_names(&file)
    }
}

/// 在单个层的流上按给定位置同步预取,返回耗时(微秒)。
fn prefetch_stream(layer: &Layer, position_ms: i64) -> u64 {
    let started = std::time::Instant::now();
    if let Some(stream) = layer.stream.borrow_mut().as_mut() {
        stream.prefetch(position_ms, LEAD_MS);
    }
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// START/RESTART 的引擎边界（REA `0x4251d8/0x425238`）：
/// 负值保留（延迟）；`>= total` 写 0；否则原值。
fn normalize_start(value: i64, total_ms: i64) -> i64 {
    if value < 0 {
        value
    } else if value >= total_ms {
        0
    } else {
        value
    }
}

fn display(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes {
        if (0x20..0x7f).contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\x{b:02x}"));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `QUERY_FIELDS_IN_ORDER` 必须是 `QueryField::order()` 的逆映射:
    /// 位集下标即引擎检查顺序,错位会让 SOUNDINFO 的执行顺序/短路判定
    /// 与 `0x44f4bc` 不符。
    #[test]
    fn query_field_order_is_an_inverse_mapping() {
        assert_eq!(QUERY_FIELDS_IN_ORDER.len(), 22);
        for (index, field) in QUERY_FIELDS_IN_ORDER.iter().enumerate() {
            assert_eq!(usize::from(field.order()), index, "{field:?}");
        }
    }
}
