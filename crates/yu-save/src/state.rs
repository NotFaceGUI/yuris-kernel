//! `SaveState`:存档/文件域的宿主状态机(B1 存档闭环)。
//!
//! # 真值边界
//!
//! 1. **容器字节级闭环**:`yu-format::yssd` 对官方 0.495 产物 parse →
//!    rebuild **逐字节一致**(269 块全量,`yu-format/tests/yssd_roundtrip.rs`)。
//! 2. **块内容 = 预约时刻的值快照**(B1,REA 取证):`SAVE[DNO]` 处理体
//!    `0x44c45c` → `0x44d73d` 在预约时刻写 btype/strict/var/clen/ulen 并
//!    取当前值压缩入表;`SAVE[FILE]`(`0x44cd5a..`)只写文件头 + 偏移表,
//!    按 DNO 升序流出**预约时**的字节;预约表**不被 flush 清空**
//!    (SAVEEND `0x44e1a0` 才清;语料 es_GSD 每次刷盘后显式 SAVEEND)。
//!    本状态机同型:`reserve` 快照、`flush` 写盘不清、`save_end` 清。
//! 3. `FILEACT`/SAVE 刷盘**默认可写**(2026-10-24 主人令;官方原版已备份
//!    `save-backup-20261024/`);显式构造只读状态机(单测)才拒绝。
//! 4. 事件是**事实记录**;SAVE/LOAD/SAVEEND 的语义经 `yu-rt` 的
//!    `SaveHost` 同步契约(B1 裁 1-A/裁 2-A)进入本状态机,事件流里的
//!    这三条不再重复消费(`apply_event` 只剩 FILEACT/SAVEINFO/FILEINFO)。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use yu_log::Diag;
use yu_rt::event::{Domain, LoadedBlock, LoadedVar, VarSnapshot, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::{ElemType, Value, VarRef, VarSpace};

use crate::error::{self, code};
use crate::fs::{NativeSaveFs, SaveFsHandle};

/// 一个存档槽文件(`save/*.sd`)的盘上事实。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotFile {
    /// 文件名(save 根内相对;CP932 解码后)。
    pub name: String,
    /// 字节数。
    pub size: u64,
    /// 块数(容器头 `+0x08`)。
    pub blocks: u32,
    /// DNO → 块变量 id(`0 = 配置/多变量等非单变量块`)。
    pub dnos: BTreeMap<u32, u16>,
}

/// 一次 `SAVE[DNO]` 预约(**值快照**,B1)。
///
/// 形态 = 官方预约表(`0x7fad1c`/`0x7fbe1c` 按 DNO 索引)的内核投影:
/// 块类型 0 = 单变量(整组快照);块类型 2 = 多变量组(逐子块,顺序 =
/// 工程变量表序)。同 DNO 重复预约:0.495/0.479 替换(REA `0x44c740`),
/// 带 `MEM` 的表(0.481/0.494/0.500/0.555)错误返回 -1(DIV-RT-078)。
#[derive(Clone, Debug, PartialEq)]
pub struct ReservedFact {
    /// `DNO` 参数(1..=1024)。
    pub dno: u32,
    /// 块类型(0 = 单变量;2 = 多变量组;与容器头一致)。
    pub btype: u8,
    /// 块头目标变量 id(块类型 2 = 0,子块各带)。
    pub var_id: u16,
    /// 块类型 0 的单变量快照(整组;标量 = 单元素)。
    pub snap: Option<VarSnapshot>,
    /// 块类型 2 的子变量 `(var_id, 快照)`。
    pub subs: Vec<(u16, VarSnapshot)>,
    /// 块类型 1 的图层图像(`SAVE[ID]` 命令时刻像素)。
    pub image: Option<yu_rt::event::CapturedImage>,
}

/// 从旧容器保留、写回时原样重放的一块。
enum PreservedBlock {
    /// 现代布局:`12 字节块头 + 压缩载荷` 原样字节。
    Modern(Vec<u8>),
    /// 旧式布局:`btype/strict/var` + 未压缩载荷。
    Legacy {
        btype: u8,
        strict: u8,
        var_id: u16,
        raw: Vec<u8>,
    },
}

/// 槽位表的确定性快照(诊断/用例摘要用;不含时间戳等易变事实)。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SaveSnapshot {
    /// 盘上槽文件(按文件名排序)。
    pub slots: Vec<SlotFile>,
    /// 当前未刷盘的 SAVE 预约(按 DNO 排序)。
    pub reservations: Vec<ReservedFact>,
    /// 累计事件计数。
    pub save_calls: u64,
    pub load_calls: u64,
    pub saveend_calls: u64,
    pub fileact_calls: u64,
}

/// 存档/文件域宿主状态。
pub struct SaveState {
    /// save 根(唯一的盘上事实来源与写盘根)。
    root: PathBuf,
    /// 文件系统端口(平台注入口;默认 [`NativeSaveFs`] = 旧 `std::fs` 行为)。
    fs: SaveFsHandle,
    /// 是否允许 SAVE 刷盘 / FILEACT 落盘(真值边界 3)。
    writable: bool,
    /// 盘上槽表(按文件名排序;`refresh_slots` 重建)。
    slots: BTreeMap<String, SlotFile>,
    /// 宿主注入的容器版本(官方 exe 的 LOAD 校验常量)。这是**写盘器常量**,
    /// 不是工程 yscfg/引擎版本:实测 0.495→`0x1E0`、0.479→`0x138`、
    /// 0.466→`0x0C0`、0.481→`0x1E1`。官方引擎 LOAD 精确比对它,不等即报
    /// 「セーブデータのバージョンが異なります」(yse 108040),所以写盘必须
    /// 用它;盘上只有本引擎旧产物时也要以它纠正
    /// (见 `docs/divergences/DIV-RT-058-save-container-version.md`)。
    container_version: Option<u32>,
    /// 从未刷新的盘上槽文件学到的容器版本(无官方 exe 可探测时的证据)。
    learned_version: Option<u32>,
    /// 盘上学到的容器布局(结构裁决;0.263 系统存档 = Legacy 记录表)。
    /// 写盘必须沿用同一布局:0.263 官方 LOAD 不认识现代 0x400 偏移表,
    /// 内核也不该把系统的 gsd/kidoku/seld 改写成另一种结构。
    learned_layout: Option<yu_format::yssd::YssdLayout>,
    /// 宿主显式注入的布局覆盖(无盘上样本时使用)。
    container_layout: Option<yu_format::yssd::YssdLayout>,
    /// 从同目录**官方存档**的图像块学到的描述符布局(A + w/h 偏移)。
    ///
    /// 容器版本 0xC0 横跨 0.2xx 与 0.45x 两代,图像布局并不随容器版本
    /// 唯一确定(0.289 官方 = A=0x2B0/+0x258;0.466 = A=0x5F0/+0x68)。
    /// 因此以盘上官方产物为准,学习优先于 `profile_for` 的静态表。
    learned_image_layout: Option<crate::image_block::Layout>,
    /// 从同目录存档学到的 btype 0 `var_id` 策略(官方 0.289/0.290 = 0)。
    learned_btype0_var_id: Option<crate::profile::Btype0VarId>,
    /// 块载荷压缩层:从盘上 `.sd` 学到的值(0.495 SDK = zlib;0.481 商业包
    /// 随包带 `YSSnp.dll` = Snappy)。`None` = 还没见过存档 ⇒ 写 zlib。
    block_codec: Option<yu_format::yssd::BlockCodec>,
    /// 图像块布局覆盖:v555 与 0.495 共用容器 `0x1E0`,但描述符分别为
    /// A=1680/+0x88 与 A=1600/+0x78;由引擎按 `SemanticProfile` 注入。
    image_layout_override: Option<crate::image_block::Layout>,
    /// 带 `MEM` 的 SAVE 表在同一写盘窗口内重复预约 DNO 是否报错。
    ///
    /// 官方 `SAVE 0x44b874:155`(v555)/`0x44dc19`(0.481)等:预约前查
    /// `DAT_0086a13c[DNO] != 0` 即错误返回 -1,不存在“同 DNO 覆盖”;
    /// 0.495/0.479 仍是既有替换语义。由引擎按
    /// `SemanticProfile::save_mem_pack` 注入。
    duplicate_dno_error: bool,
    /// 未刷盘预约(DNO → 快照)。旧版同 DNO 覆盖;带 `MEM` 的表由
    /// `duplicate_dno_error` 在预约入口拒绝重复(DIV-RT-078)。
    reservations: BTreeMap<u32, ReservedFact>,
    /// 当前写盘窗口已暂存的 DNO(官方 `DAT_0086a13c` 的占用表)。
    ///
    /// 每次成功序列化(`SAVE[FILE]`/`SAVE[MEM]`)后清零,对应官方
    /// `FUN_00469ac0(-1)` 释放全部块缓冲;重复预约只在同一窗口内成立。
    /// 包含 `SAVE[MEM=99999]` 立即占用的 DNO=1024。
    staged_dnos: BTreeSet<u32>,
    /// 当前窗口由**普通 SAVE 预约**暂存的 DNO(不含内存包)。
    ///
    /// 用于区分“普通 1024 先、包后到”与已刷盘旧预约:前者包覆盖时
    /// 需要留痕,后者只是更新盘上已有块。
    staged_blocks: BTreeSet<u32>,
    /// `SAVE[MEM=n]` 的内存存档槽(n → 容器字节)。
    ///
    /// v555 处理体(`0x44b874`):`SAVE[MEM=n]` 把当前预约表按与
    /// `SAVE[FILE]` **相同的 YSSD 容器**序列化到 `DAT_008670c0[n]`,
    /// 容量 `DAT_008678a0[n]`;`LOAD[MEM=n]` 从同一槽读(读偏移
    /// `DAT_00868860[n]`)。槽号是脚本表达式,实测覆盖 `0..=90000+`
    /// (<v555-pc> `SAVE[MEM=@base+90000]`),所以用稀疏表,不设人为上限。
    ///
    /// `MEM=99999` 是独立分支(`FUN_0044d7a8`:把 0..499 号槽打包到
    /// `DAT_0086a03c`),不是普通槽;本状态机不把它塞进本表。
    mem_slots: BTreeMap<u32, Vec<u8>>,
    /// `SAVE[MEM=99999]` 的打包结果(官方 `DAT_0086a03c`)。
    ///
    /// 格式(REA `0x44d7a8`):**完整 YSSD 块体** = 12 字节头
    /// `0,1,0u16,u32 打包总长,u32 解包总长` + 500 条
    /// `u32 原始长 | u32 压缩长 | 压缩数据`。这 12 字节头就是外层
    /// DNO=1024 块头,写盘时直接 `set_block(1024, 本缓冲)`;读侧
    /// `FUN_004453f4` 先读同一 12 字节块头,再读 500 条槽记录。
    packed_mem: Option<Vec<u8>>,
    /// `pack_mem()` 之后等待下一次 `SAVE[FILE]` 写入 DNO=1024;写盘成功后
    /// 消费。系统存档(gsd/config/...)不调用 `MEM=99999`,因此不会带该块。
    mem_pack_pending: bool,
    /// 诊断(容量上限 [`MAX_DIAGS`],超限丢最旧并记账)。
    diags: std::collections::VecDeque<Diag>,
    diags_dropped: u64,
    save_calls: u64,
    load_calls: u64,
    saveend_calls: u64,
    fileact_calls: u64,
}

/// 诊断上限(与 `Engine` 侧 sound 诊断同量级)。
pub const MAX_DIAGS: usize = 8192;

/// 单个 `SAVE[MEM]` 内存槽容器的原始长度上限。
///
/// `LOAD[FILE DNO=1024]` 会按 500 个槽头声明的 `raw_len` 逐个解压;伪造存档
/// 可把放大倍数拉到 ×500。正常槽是完整 YSSD 容器(样本最大 1 MB 级),
/// 64 MiB 足够且能挡住 OOM。
pub const MAX_MEM_SLOT_BYTES: u32 = 64 * 1024 * 1024;

/// save 根的「脚本可见投影」:CP932 编码(不可表示字符→`?`)再解码回
/// `String`。
///
/// 宿主把 `$_SAVE_PATH` 注入脚本时用的是 `Codec::encode_lossy`
/// (`yu-engine::host_paths::script_text_bytes` 同口径);脚本再把这个
/// 前缀拼上文件名交给 `FILEACT`。含中文/韩文的工程根在投影里变成 `?`,
/// 与真实 Unicode 根不相等,必须先按投影匹配、再把相对部分接回真实根。
fn script_visible_root(root: &Path) -> PathBuf {
    use yu_format::Codec;
    let text = root.to_string_lossy().replace('\\', "/");
    let bytes = Codec::Cp932.encode_lossy(&text, b"save-root");
    Codec::Cp932
        .decode(&bytes, b"save-root")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(text))
}

impl SaveState {
    /// 构造。`writable = false` 时 FILEACT 的删除/复制被拒绝并挂号。
    ///
    /// 文件系统走平台原生实现（桌面 / Android 均有真实文件系统，行为与
    /// 旧直连 `std::fs` 逐字节一致）；无文件系统的宿主用
    /// [`Self::with_fs`] 注入自己的端口。
    pub fn new(root: impl Into<PathBuf>, writable: bool) -> Self {
        Self::with_fs(root, writable, SaveFsHandle::new(NativeSaveFs))
    }

    /// 构造并注入文件系统端口（跨平台注入口）。
    pub fn with_fs(root: impl Into<PathBuf>, writable: bool, fs: SaveFsHandle) -> Self {
        Self {
            root: root.into(),
            fs,
            writable,
            slots: BTreeMap::new(),
            container_version: None,
            learned_version: None,
            learned_layout: None,
            container_layout: None,
            learned_image_layout: None,
            learned_btype0_var_id: None,
            block_codec: None,
            image_layout_override: None,
            duplicate_dno_error: false,
            reservations: BTreeMap::new(),
            staged_dnos: BTreeSet::new(),
            staged_blocks: BTreeSet::new(),
            mem_slots: BTreeMap::new(),
            packed_mem: None,
            mem_pack_pending: false,
            diags: std::collections::VecDeque::new(),
            diags_dropped: 0,
            save_calls: 0,
            load_calls: 0,
            saveend_calls: 0,
            fileact_calls: 0,
        }
    }

    /// 文件系统端口句柄（宿主诊断/复用）。
    pub fn fs(&self) -> &SaveFsHandle {
        &self.fs
    }

    /// save 根。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// FILEACT 是否允许落盘。
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// 当前盘上槽表(`refresh_slots` 的缓存视图)。
    pub fn slots(&self) -> impl Iterator<Item = &SlotFile> {
        self.slots.values()
    }

    /// 当前未刷盘预约数。
    pub fn reservations_len(&self) -> usize {
        self.reservations.len()
    }

    /// 当前内存存档槽数(`SAVE[MEM]` 写入后保留;`SAVEEND` 不清它们,
    /// 官方 `SAVEEND` 只清预约表)。
    #[must_use]
    pub fn mem_slots_len(&self) -> usize {
        self.mem_slots.len()
    }

    /// 一个内存存档槽的原始容器字节。
    #[must_use]
    pub fn mem_slot(&self, slot: u32) -> Option<&[u8]> {
        self.mem_slots.get(&slot).map(Vec::as_slice)
    }

    /// 确定性快照(用例摘要/诊断)。
    #[must_use]
    pub fn snapshot(&self) -> SaveSnapshot {
        SaveSnapshot {
            slots: self.slots.values().cloned().collect(),
            reservations: self.reservations.values().cloned().collect(),
            save_calls: self.save_calls,
            load_calls: self.load_calls,
            saveend_calls: self.saveend_calls,
            fileact_calls: self.fileact_calls,
        }
    }

    /// 取走诊断(最旧在前;调用方负责消费)。
    pub fn take_diags(&mut self) -> Vec<Diag> {
        std::mem::take(&mut self.diags).into_iter().collect()
    }

    /// 累计被丢弃的诊断数(超限记账)。
    pub fn diags_dropped(&self) -> u64 {
        self.diags_dropped
    }

    fn push_diag(&mut self, diag: Diag) {
        if self.diags.len() >= MAX_DIAGS {
            self.diags.pop_front();
            self.diags_dropped += 1;
        }
        self.diags.push_back(diag);
    }

    /// 重新扫描 save 根,重建盘上槽表。每个 `.sd` 只读头部与偏移表
    /// (不逐块解压;大存档也不贵)。解析失败的文件挂号并跳过,
    /// 不影响其余槽。
    pub fn refresh_slots(&mut self) {
        self.slots.clear();
        let Ok(entries) = self.fs.list(&self.root) else {
            return;
        };
        // 盘上容器版本样本(名字 + 版本);循环后统一选举,见 `elect_version`。
        let mut versions: Vec<(String, u32)> = Vec::new();
        // 盘上布局:同目录只该有一种;若混入了本引擎早先写错的现代容器,
        // 以旧式(Legacy)为准 —— 能写出 Legacy 的目录说明官方引擎是旧式,
        // 现代文件反而是本引擎的旧产物。
        let mut saw_legacy = false;
        let mut saw_modern = false;
        for entry in entries {
            // 与旧 `path.extension() == Some("sd")` 同口径（大小写敏感）。
            if entry.is_dir || !entry.name.ends_with(".sd") {
                continue;
            }
            let name = entry.name.clone();
            let path = self.root.join(&name);
            let Ok(bytes) = self.fs.read(&path) else {
                self.push_diag(error::recoverable(
                    code::FILE_READ,
                    format!("槽文件不可读: {name}"),
                ));
                continue;
            };
            match yu_format::yssd::YssdSave::parse(&bytes, name.as_bytes()) {
                Ok(save) => {
                    versions.push((name.clone(), save.version));
                    match save.layout {
                        yu_format::yssd::YssdLayout::Legacy => saw_legacy = true,
                        yu_format::yssd::YssdLayout::Modern => saw_modern = true,
                    }
                    // 压缩层同样只学一次:取**第一条能判定**的单层块
                    // (`btype 2` 的外层裸流与 `DNO=1024` 嵌套槽判不了,跳过)。
                    if self.block_codec.is_none() {
                        self.block_codec = save
                            .entries
                            .iter()
                            .find_map(yu_format::yssd::BlockCodec::detect);
                    }
                    let mut dnos = BTreeMap::new();
                    let mut saw_btype0 = false;
                    let mut nonzero_var = false;
                    for entry in &save.entries {
                        // 配置/多变量块没有单一目标变量 ⇒ 记 0。
                        let var = if entry.btype == 0 { entry.var_id } else { 0 };
                        dnos.insert(entry.dno, var);
                        if entry.btype == 0 {
                            saw_btype0 = true;
                            nonzero_var |= entry.var_id != 0;
                        }
                        // 图像块布局从**官方产物**学:容器 0xC0 横跨两代,
                        // 静态表不足以唯一确定(0.289 = A0x2B0,0.466 = A0x5F0)。
                        if entry.btype == 1 && self.learned_image_layout.is_none() {
                            if let Ok(raw) = entry.decompress(name.as_bytes()) {
                                if let Some(layout) = crate::image_block::detect_layout(&raw) {
                                    self.learned_image_layout = Some(layout);
                                    let detail = format!(
                                        "图像块布局从 {name} 学到 A={} w/h@+{:#x}",
                                        layout.descriptor_len, layout.wh_offset
                                    );
                                    self.push_diag(error::info(code::CONTAINER, detail));
                                }
                            }
                        }
                    }
                    if saw_btype0 {
                        self.learned_btype0_var_id = Some(if nonzero_var {
                            crate::profile::Btype0VarId::Actual
                        } else {
                            crate::profile::Btype0VarId::Zero
                        });
                    }
                    self.slots.insert(
                        name.to_string(),
                        SlotFile {
                            name: name.to_string(),
                            size: bytes.len() as u64,
                            blocks: save.entries.len() as u32,
                            dnos,
                        },
                    );
                }
                Err(diag) => {
                    self.push_diag(error::recoverable(
                        code::CONTAINER,
                        format!("槽文件解析失败: {name}: {diag}"),
                    ));
                }
            }
        }
        // 盘上没有任何可解析的 `.sd`(或目录暂时不可读)⇒ 保留旧学习值;
        // 有样本则重算(混合目录里本引擎旧产物可能污染多数票,选举规则
        // 见 [`elect_version`])。
        if !versions.is_empty() {
            self.learned_version = elect_version(&versions);
        }
        if saw_legacy {
            self.learned_layout = Some(yu_format::yssd::YssdLayout::Legacy);
        } else if saw_modern {
            self.learned_layout = Some(yu_format::yssd::YssdLayout::Modern);
        }
    }

    /// 消费一条域事件(`Vm::emit` 在**命令时刻**同步喂入;
    /// 只关心 `Domain::Save | Domain::File`)。参数名经工程 `yscm` 取。
    pub fn apply_event(&mut self, ev: &VmEvent, yscm: &YscmTable) {
        let VmEvent::DomainCall {
            frame,
            domain: Domain::Save | Domain::File,
            name,
            ..
        } = ev
        else {
            return;
        };
        let args: Vec<(String, &Value)> = ev
            .domain_args(yscm)
            .map(|list| {
                list.into_iter()
                    .map(|a| (a.name.into_owned(), a.value))
                    .collect()
            })
            .unwrap_or_default();
        let command = name.as_str();
        match command {
            "SAVE" | "LOAD" | "SAVEEND" => {
                // B1:这三条经 `SaveHost` 同步契约处理(预约/刷盘/拉取都在
                // 命令时刻),事件流里不再重复消费(计数走同步路径)。
            }
            "FILEACT" => {
                self.fileact_calls += 1;
                self.apply_fileact(*frame, &args);
            }
            "SAVEINFO" => {
                // 官方 no-op(REA `0x44e1c8`:守卫后 `xor eax,eax;
                // pop ecx; ret`;不读参数/不写 LET)。VM 已按 `Noop` 分派,
                // 不会再把 SAVEINFO 送进存档域;这里保留空分支兼容旧事件流,
                // 不再产生「未取证」误报。
            }
            "FILEINFO" => {
                // 查询**已全部由内核实现**(`op_fileinfo`):`EXIST` 走封包/散盘
                // 四策略(REA 0x44286c→0x44316c),`SIZE` 走 `FindFirstFileA`
                // (0x443572),`RELATION` 走 `FindExecutableA`(0x4429e6)。
                // 内核自己会为真正未实现的支(如 `FOLDER`)发带位置的诊断,
                // 宿主这里**不得**再对每条事件无条件报「SIZE/RELATION 未实现」
                // —— 那会产出与事实相反的误报(演出1 实测 626 条)。
                // 事件仍计入域计数,供诊断面板观察调用量。
            }
            other => {
                self.push_diag(error::at_command(
                    error::unimplemented(
                        code::COMMAND_UNIMPLEMENTED,
                        format!("存档/文件域命令 {other} 未接线"),
                    ),
                    *frame,
                    other,
                ));
            }
        }
    }

    // ---------------------------------------------------- 同步契约(B1)

    /// `SAVE[DNO=n SET=@x]`:预约一块(块类型 0),**快照当前值**
    /// (REA `0x44d73d`)。同 DNO 语义分代:0.495/0.479 替换(`0x44c740`),
    /// 带 `MEM` 的表(0.481/0.494/0.500/0.555)直接错误 -1
    /// (`0x44b874:155`,DIV-RT-078)。
    pub fn reserve(&mut self, dno: u32, var: VarRef, snap: &VarSnapshot) -> Result<(), Diag> {
        self.save_calls += 1;
        self.check_reservable_dno(dno)?;
        self.reservations.insert(
            dno,
            ReservedFact {
                dno,
                btype: 0,
                var_id: var.id,
                snap: Some(snap.clone()),
                subs: Vec::new(),
                image: None,
            },
        );
        self.staged_dnos.insert(dno);
        self.staged_blocks.insert(dno);
        Ok(())
    }

    /// `SAVE[DNO=n G_<族><组>=1]`:预约一块(块类型 2),逐子块快照
    /// (REA `0x44ca8a..0x44cc57`;顺序 = 工程变量表序)。
    pub fn reserve_group(
        &mut self,
        dno: u32,
        _ty: ElemType,
        _group: u8,
        vars: &[(u16, VarSnapshot)],
    ) -> Result<(), Diag> {
        self.save_calls += 1;
        self.check_reservable_dno(dno)?;
        self.reservations.insert(
            dno,
            ReservedFact {
                dno,
                btype: 2,
                var_id: 0,
                snap: None,
                subs: vars.to_vec(),
                image: None,
            },
        );
        self.staged_dnos.insert(dno);
        self.staged_blocks.insert(dno);
        Ok(())
    }

    /// `SAVE[DNO=n ID=图层]`:预约一块(块类型 1),内容 = 命令时刻图层
    /// 表面像素(`image_block::encode` 组装段长表 + 两段)。
    pub fn reserve_image(
        &mut self,
        dno: u32,
        image: &yu_rt::event::CapturedImage,
    ) -> Result<(), Diag> {
        self.save_calls += 1;
        self.check_reservable_dno(dno)?;
        let expected = image.len_bytes();
        if image.rgba.len() != expected || expected == 0 {
            return Err(error::recoverable(
                code::IMAGE_SHAPE,
                format!(
                    "SAVE[ID] 图像形状非法: {}x{} 需要 {} 字节,实有 {}",
                    image.width,
                    image.height,
                    expected,
                    image.rgba.len()
                ),
            ));
        }
        self.reservations.insert(
            dno,
            ReservedFact {
                dno,
                btype: 1,
                var_id: 0,
                snap: None,
                subs: Vec::new(),
                image: Some(image.clone()),
            },
        );
        self.staged_dnos.insert(dno);
        self.staged_blocks.insert(dno);
        Ok(())
    }

    /// 当前写盘将采用的存档容器版本(宿主注入优先,其次盘上学到的)。
    #[must_use]
    pub fn container_version(&self) -> Option<u32> {
        self.container_version.or(self.learned_version)
    }

    /// 当前写盘将采用的容器布局(宿主注入优先,其次盘上学到的;缺省现代)。
    #[must_use]
    pub fn container_layout(&self) -> yu_format::yssd::YssdLayout {
        self.container_layout
            .or(self.learned_layout)
            .unwrap_or(yu_format::yssd::YssdLayout::Modern)
    }

    /// 当前布局允许的 `SAVE/LOAD` DNO 上限。
    ///
    /// 现代块表是 `1..=1024`(0.495 手册值域);旧式记录表没有偏移表,
    /// 官方 0.263 的存档界面实际使用 1301..1307 / 2010 号元数据块
    /// (`es_select.yst` / `es_saveload.yst` 实测),因此不设人为上限。
    #[must_use]
    pub fn dno_limit(&self) -> u32 {
        match self.container_layout() {
            yu_format::yssd::YssdLayout::Modern => 1024,
            yu_format::yssd::YssdLayout::Legacy => u32::MAX,
        }
    }

    /// 宿主显式指定容器布局(无盘上样本时的兜底;有样本时以盘上为准)。
    pub fn set_container_layout(&mut self, layout: yu_format::yssd::YssdLayout) {
        self.container_layout = Some(layout);
    }

    /// 本次写盘采用的图像块描述符布局。
    ///
    /// 优先级:宿主显式覆盖(v555 语义)→ 同目录官方存档学到的布局 →
    /// `profile_for(容器版本)` 静态表。容器版本 0xC0 横跨 0.2xx/0.45x
    /// 两代图像布局,静态表只能兜底,盘上官方产物才是事实。
    #[must_use]
    pub fn effective_image_layout(&self, version: u32) -> Option<crate::image_block::Layout> {
        self.image_layout_override
            .or(self.learned_image_layout)
            .or_else(|| crate::image_block::layout_for_container_version(version))
    }

    /// 宿主注入**官方引擎的写盘容器版本**(官方 exe LOAD 校验常量)。
    ///
    /// 这是写盘器常量,不是工程 yscfg/引擎版本(0.495 工程 yscfg 是
    /// `0x1EF`,但官方 0.495 写/读的容器版本是 `0x1E0`)。官方 LOAD 精确
    /// 比对它,因此它优先于盘上学到的值:混合目录(本引擎旧产物 + 官方
    /// 存档)里只有它保证官方读得动。
    pub fn set_container_version(&mut self, version: u32) {
        self.container_version = Some(version);
    }

    /// 盘上学到的块压缩层(`None` = 还没见过存档,写盘按 zlib)。
    #[must_use]
    pub fn block_codec(&self) -> Option<yu_format::yssd::BlockCodec> {
        self.block_codec
    }

    /// 宿主显式指定块压缩层(引擎代号信号:随包带 `YSSnp.dll` = Snappy)。
    ///
    /// 优先于「从盘上存档学到的」:混合目录(本引擎早先写出的是 zlib、官方
    /// 存档是 Snappy)里以引擎代号为准,才不会再写出下一代不认的块。
    pub fn set_block_codec(&mut self, codec: yu_format::yssd::BlockCodec) {
        self.block_codec = Some(codec);
    }

    /// 覆盖图像块描述符布局。`None` = 继续按容器版本档案选。
    ///
    /// v555 与 0.495 共用容器 `0x1E0`;写侧只有语义层知道当前是 v555,
    /// 因此由引擎在装配时注入 `LAYOUT_V555`。
    pub fn set_image_layout_override(&mut self, layout: Option<crate::image_block::Layout>) {
        self.image_layout_override = layout;
    }

    /// 声明 v555 的「同一写盘窗口重复预约 DNO = 错误」语义。
    ///
    /// 证据:v555 `SAVE 0x44b874:155` 在写块前查 `DAT_0086a13c[DNO]` 非零
    /// 即 `FUN_0046c040` + 返回 -1;整个处理体没有 1024 特例。0.495 及更早
    /// 保持既有「同 DNO 替换」(`DIV-RT-042`/`0x44c740`)。
    pub fn set_duplicate_dno_error(&mut self, reject: bool) {
        self.duplicate_dno_error = reject;
    }

    /// 预约 DNO 的统一校验。
    ///
    /// 下界交给 VM(`FILE` 1 基、`MEM` 0 基);宿主接受 0..=1024,避免
    /// `SAVE[MEM=n DNO=0]` 被宿主误判致命。
    ///
    /// **1024 不是保留号**:带 `MEM` 的 SAVE 处理体对普通
    /// `SAVE[DNO=1024 SET=…]` 与其它 DNO 同路(证据:全函数无 0x400
    /// 比较);`SAVE[MEM=99999]` 的包由 `pack_mem()` 直接写 DNO=1024
    /// 块缓冲。普通块重复预约由 [`Self::set_duplicate_dno_error`] 拒绝;
    /// 包与普通 1024 相遇时包覆盖(官方不查重复)。
    fn check_reservable_dno(&self, dno: u32) -> Result<(), Diag> {
        let limit = self.dno_limit();
        if dno > limit {
            return Err(error::recoverable(
                code::ARG_RANGE,
                format!("SAVE DNO={dno} 越界(0..={limit})"),
            ));
        }
        if self.duplicate_dno_error && self.staged_dnos.contains(&dno) {
            return Err(error::recoverable(
                code::ARG_RANGE,
                format!(
                    "带 MEM 的 SAVE DNO={dno} 在同一写盘窗口内重复预约\
                     (官方 SAVE 处理体的重复检查直接返回 -1,不覆盖前一块)"
                ),
            ));
        }
        Ok(())
    }

    /// `SAVE[FILE="x"]`:刷盘。按 DNO 升序流出**预约时**的快照
    /// (REA `0x44cd5a..0x44ceab`:写头/偏移表 + 逐块写;预约表不清)。
    ///
    /// 容器版本优先级(2026-11-15 修正):
    /// 1. 宿主注入的官方 exe 校验常量([`Self::set_container_version`]);
    /// 2. 同目录 `.sd` 学到的版本(官方存档是盘上事实);
    /// 3. 目标文件自己的版本(读改写兼容);
    /// 4. 按压缩层的现代默认([`yu_format::yssd::BlockCodec::default_container_version`]),
    ///    并记一条 verbose 诊断(这是兜底,不是取证)。
    pub fn flush(&mut self, file: &str) -> Result<(), Diag> {
        if !self.writable {
            return Err(error::recoverable(
                code::WRITE_REFUSED,
                format!("SAVE[FILE={file}] 拒绝:save 根为只读模式(显式构造)"),
            ));
        }
        let path = self.confined_path(file)?;
        let target_version = self
            .fs
            .read_prefix(&path, 8)
            .ok()
            .and_then(|head| container_version_of(&head));
        let mut image_layout_diags: Vec<Diag> = Vec::new();
        let source = format!("SAVE[FILE={file}]");
        // `SAVE[MEM=99999]` 预处理过的 500 槽内存包:紧接的文件存档把它
        // 原样写成 DNO=1024 块体(官方 `FUN_0044d7a8` 的 12 字节块头 +
        // 500 条槽记录)。系统存档不调用 MEM=99999,因此没有该块。
        let mem_pack_block = if self.mem_pack_pending {
            self.packed_mem.clone()
        } else {
            None
        };
        let had_pack = mem_pack_block.is_some();
        if had_pack && !Self::is_player_save_name(file) {
            // 官方消费时机仍按「下一次 SAVE[FILE]」建模(DIV-RT-075 §5);
            // 系统存档先到时显式留痕,便于实机发现包写错文件。
            image_layout_diags.push(error::verbose(
                code::CONTAINER,
                format!(
                    "SAVE[FILE={file}] 带走了 SAVE[MEM=99999] 内存包(文件名不是 save*;\
                     官方消费时机未逐分支取证)"
                ),
            ));
        }
        // 旧容器读/解析失败只挂号并走“从零重建”(保持既有可玩性);
        // 只有 NotFound 才是真正的空表。
        let (target_layout, preserved) = match self.existing_blocks(&path) {
            Ok(preserved) => preserved,
            Err(d) => {
                image_layout_diags.push(d);
                (None, BTreeMap::new())
            }
        };
        let bytes = self.build_container(
            target_layout,
            target_version,
            &source,
            &mut image_layout_diags,
            preserved,
            mem_pack_block,
        )?;
        self.fs.write(&path, &bytes).map_err(|e| {
            // 诊断必须带**解析后的绝对路径**:只报 `config.sd` 时「写到哪、
            // 目录存不存在、是否被别的进程占着」全都看不出来(实测
            // `os error 5` 就是靠这条路径定位的)。
            error::recoverable(
                code::FILE_WRITE,
                format!("SAVE[FILE={file}] 写入失败: {e}(目标 {})", path.display()),
            )
        })?;
        if had_pack {
            // 官方 `FUN_00469ac0(-1)` 序列化后释放块缓冲,包也不复存在。
            self.mem_pack_pending = false;
            self.packed_mem = None;
        }
        // 官方 `FUN_00469ac0(-1)`:写完文件后释放全部块缓冲/占用表,
        // 下一窗口的同 DNO 预约重新从零开始。这里必须连 reservations
        // 一起清:块快照是**本次写盘窗口**的数据,留着会泄漏到下一个
        // SAVE[FILE](实测主存档的 DNO=5 全局块被写进 kidoku.sd,官方
        // LOAD 时维数不符)。
        self.reservations.clear();
        self.staged_dnos.clear();
        self.staged_blocks.clear();
        self.refresh_slots();
        for diag in image_layout_diags {
            self.push_diag(diag);
        }
        Ok(())
    }

    /// `SAVE[MEM=n]`:把当前预约表序列化到内存槽(REA 555 `0x44b874`
    /// 的 MEM 分支;容器与 `SAVE[FILE]` 完全同型)。
    ///
    /// 与 [`Self::flush`] 的差别只有目标:不写盘、不刷新盘上槽表,也**不**
    /// 受 `writable` 限制(那是对游戏目录的写保护,不是运行期内存状态)。
    /// 预约表同样不清(官方 `SAVEEND` 才清)。
    pub fn save_mem(&mut self, slot: u32) -> Result<(), Diag> {
        let mut diags = Vec::new();
        let (target_layout, preserved) = (None, BTreeMap::new());
        // 官方 MEM 分支序列化的是当前块缓冲,`SAVE[MEM=99999]` 的包
        // 已经暂存在 DNO=1024 缓冲里,因此内存槽容器也带该块;序列化
        // 后 `FUN_00469ac0(-1)` 清全部缓冲,包不再等下一次文件存档。
        let mem_pack_block = if self.mem_pack_pending {
            self.packed_mem.clone()
        } else {
            None
        };
        let had_pack = mem_pack_block.is_some();
        let bytes = self.build_container(
            target_layout,
            None,
            &format!("SAVE[MEM={slot}]"),
            &mut diags,
            preserved,
            mem_pack_block,
        )?;
        self.mem_slots.insert(slot, bytes);
        if had_pack {
            // 官方 `FUN_00469ac0(-1)` 序列化后释放块缓冲,包也不复存在。
            self.mem_pack_pending = false;
            self.packed_mem = None;
        }
        // `SAVE[MEM=n]` 与 `SAVE[FILE]` 共用块缓冲;官方处理体返回前也调
        // `FUN_00469ac0(-1)`(0x44b874 MEM 分支),块快照/占用表同样清零;
        // 否则下一次 SAVE[FILE] 会把本次内存存档的块一起写进文件。
        self.reservations.clear();
        self.staged_dnos.clear();
        self.staged_blocks.clear();
        for diag in diags {
            self.push_diag(diag);
        }
        Ok(())
    }

    /// `SAVE[MEM=99999]`:把 0..499 号内存槽打包成官方 `DAT_0086a03c` 形态。
    ///
    /// 证据(REA 555 `0x44d7a8`):
    /// - 12 字节头:`0` / `1` / `u16 0` / `u32 packed_total` /
    ///   `u32 unpacked_total`;
    /// - 每槽 `u32 raw_len | u32 comp_len | comp`;空槽 raw/comp 均为 0、
    ///   不写数据;
    /// - `packed_total = Σ(8 + comp_len)`,`unpacked_total = Σ(8 + raw_len)`
    ///   (均不含 12 字节头);
    /// - 压缩分支由 `DAT_00872164` 选:0 → `compress2(level=1)`(zlib),
    ///   非 0 → `YSSnp_Compress`。555 构建全量反编译只有读点、没有写点
    ///   (BSS 初值 0);0.481/0.500 官方存档的包槽首字节仍是 `78 01`。
    ///   没有证据表明运行期会进入 Snappy 分支,故按 zlib level 1 对齐
    ///   (`aligned-stub`),不跟随存档容器的 Snappy 层。
    ///
    /// 产物是**完整 YSSD 块体**(12 字节块头 + 500 条槽记录),立即作为
    /// DNO=1024 暂存块;下一次 `SAVE[FILE]` 或 `SAVE[MEM=n]` 序列化块表
    /// 时写出,成功后清除缓冲(官方 `FUN_00469ac0(-1)`)。
    pub fn pack_mem(&mut self) -> Result<(), Diag> {
        let mut body = Vec::new();
        let mut packed_total: u32 = 0;
        let mut unpacked_total: u32 = 0;
        for slot in 0..500u32 {
            let raw = self.mem_slots.get(&slot).map(Vec::as_slice).unwrap_or(&[]);
            let raw_len = u32::try_from(raw.len()).map_err(|_| {
                error::fatal(
                    code::INTERNAL,
                    format!("SAVE[MEM=99999]: 槽 {slot} 长度 {} 超过 u32", raw.len()),
                )
            })?;
            // 空槽官方写 0/0(不调用压缩器):`sStack_1c` 在 0 长时为 0,
            // 且只有 raw_len > 0 才写压缩数据。
            let compressed = if raw.is_empty() {
                Vec::new()
            } else {
                yu_format::yssd::zlib_compress_level1(raw)
            };
            let comp_len = u32::try_from(compressed.len()).map_err(|_| {
                error::fatal(
                    code::INTERNAL,
                    format!("SAVE[MEM=99999]: 槽 {slot} 压缩长超过 u32"),
                )
            })?;
            let add = |total: u32, n: u32| {
                total.checked_add(8 + n).ok_or_else(|| {
                    error::fatal(
                        code::INTERNAL,
                        "SAVE[MEM=99999]: 打包总长超过 u32(官方 32 位头同型)",
                    )
                })
            };
            packed_total = add(packed_total, comp_len)?;
            unpacked_total = add(unpacked_total, raw_len)?;
            body.extend_from_slice(&raw_len.to_le_bytes());
            body.extend_from_slice(&comp_len.to_le_bytes());
            body.extend_from_slice(&compressed);
        }
        let mut out = Vec::with_capacity(12 + body.len());
        out.push(0);
        out.push(1);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&packed_total.to_le_bytes());
        out.extend_from_slice(&unpacked_total.to_le_bytes());
        out.extend_from_slice(&body);
        self.packed_mem = Some(out);
        self.mem_pack_pending = true;
        // 官方 `FUN_0044d82c` 把包直接写进块缓冲 `DAT_0086a03c`
        // = 块指针数组(基址 `0x86903c`)的 DNO=1024 项(`0x86a03c`),即**立即暂存** DNO=1024;同窗口已有的
        // 普通 1024 预约被覆盖(官方不查重复),包后普通 1024 再预约则
        // 命中重复检查(0x44b874:155)。
        if self.staged_blocks.remove(&1024) {
            self.push_diag(error::verbose(
                code::CONTAINER,
                "SAVE[MEM=99999] 内存包覆盖同窗口预约的 DNO=1024\
                 (官方包直接写块缓冲,不执行重复检查)"
                    .to_string(),
            ));
        }
        // 旧窗口残留的 1024 预约也一并丢弃:包会覆盖盘上该块。
        self.reservations.remove(&1024);
        self.staged_dnos.insert(1024);
        Ok(())
    }

    /// 上次 `SAVE[MEM=99999]` 的打包缓冲(官方 `DAT_0086a03c` 形态)。
    #[must_use]
    pub fn packed_mem(&self) -> Option<&[u8]> {
        self.packed_mem.as_deref()
    }

    /// `LOAD[FILE DNO=1024]`:读取官方 500 槽内存打包块。
    ///
    /// 证据(v555 `0x4447c8` → `FUN_004453f4`):
    /// - 文件仍是 YSSD 容器;块头 12 字节 = `btype=0 strict=1 var=0
    ///   clen packed_total ulen unpacked_total`,**块载荷**是 500 条
    ///   `u32 raw_len | u32 comp_len | comp_len 字节 zlib`,载荷里**没有**
    ///   第二份 12 字节头;
    /// - `raw_len == 0` 是空槽(官方同时写 `comp_len=0`);
    /// - 读入后填 `DAT_008670c0[0..500]`,脚本侧 `LET` 不参与。
    ///
    /// 当前只按 `DAT_00872164 == 0`(zlib)分支实现;该全局在 555 构建里
    /// 是 BSS 0,未发现写点。文件或块缺失报 recoverable,由 VM 继续。
    pub fn load_mem_pack(&mut self, file: &str) -> Result<(), Diag> {
        self.load_calls += 1;
        let path = self.confined_path(file)?;
        let bytes = self.read_save_file(file, &path)?;
        let save = yu_format::yssd::YssdSave::parse(&bytes, file.as_bytes())
            .map_err(|d| error::recoverable(code::CONTAINER, format!("LOAD[FILE={file}] {d}")))?;
        let Some(entry) = save.entry(1024) else {
            return Err(error::recoverable(
                code::FILE_MISSING,
                format!("LOAD[FILE={file} DNO=1024] 不在容器"),
            ));
        };
        if entry.btype != 0 || entry.strict != 1 || entry.var_id != 0 {
            return Err(error::recoverable(
                code::CONTAINER,
                format!(
                    "LOAD[FILE={file} DNO=1024] 块头非 0/1/0: btype={} strict={} var={}",
                    entry.btype, entry.strict, entry.var_id
                ),
            ));
        }
        let payload = entry.compressed.as_slice();
        let mut off = 0usize;
        let mut packed_total = 0u64;
        let mut unpacked_total = 0u64;
        let mut slots = BTreeMap::new();
        for slot in 0..500u32 {
            let Some(head) = payload.get(off..off + 8) else {
                return Err(error::recoverable(
                    code::CONTAINER,
                    format!("LOAD[FILE={file} DNO=1024] 槽 {slot} 头越界(off={off})"),
                ));
            };
            let raw_len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
            let comp_len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
            off += 8;
            packed_total += 8 + u64::from(comp_len);
            unpacked_total += 8 + u64::from(raw_len);
            if raw_len == 0 {
                if comp_len != 0 {
                    return Err(error::recoverable(
                        code::CONTAINER,
                        format!(
                            "LOAD[FILE={file} DNO=1024] 槽 {slot} raw_len=0 但 comp_len={comp_len}"
                        ),
                    ));
                }
                continue;
            }
            if raw_len > MAX_MEM_SLOT_BYTES {
                return Err(error::recoverable(
                    code::CONTAINER,
                    format!(
                        "LOAD[FILE={file} DNO=1024] 槽 {slot} raw_len={raw_len} 超过上限 \
                         {MAX_MEM_SLOT_BYTES}"
                    ),
                ));
            }
            let comp_len = usize::try_from(comp_len).map_err(|_| {
                error::recoverable(
                    code::CONTAINER,
                    format!("LOAD[FILE={file} DNO=1024] 槽 {slot} 压缩长超过 usize"),
                )
            })?;
            let Some(comp) = payload.get(off..off + comp_len) else {
                return Err(error::recoverable(
                    code::CONTAINER,
                    format!(
                        "LOAD[FILE={file} DNO=1024] 槽 {slot} 压缩数据越界(off={off}, len={comp_len})"
                    ),
                ));
            };
            off += comp_len;
            let raw = yu_format::yssd::zlib_decompress(comp, raw_len, file.as_bytes(), 1024)
                .map_err(|d| {
                    error::recoverable(
                        code::CONTAINER,
                        format!("LOAD[FILE={file} DNO=1024] 槽 {slot}: {d}"),
                    )
                })?;
            slots.insert(slot, raw);
        }
        if off != payload.len() || packed_total != payload.len() as u64 {
            return Err(error::recoverable(
                code::CONTAINER,
                format!(
                    "LOAD[FILE={file} DNO=1024] 槽区长度不符: 消耗 {off}/{}",
                    payload.len()
                ),
            ));
        }
        if u64::from(entry.ulen) != unpacked_total {
            return Err(error::recoverable(
                code::CONTAINER,
                format!(
                    "LOAD[FILE={file} DNO=1024] 块头 ulen={} 与槽头推算 {unpacked_total} 不符",
                    entry.ulen
                ),
            ));
        }
        // 官方包固定覆盖 0..499;更高号稀疏槽(<v555-pc> 90000+ 族)保留。
        self.mem_slots.retain(|slot, _| *slot >= 500);
        self.mem_slots.extend(slots);
        Ok(())
    }

    /// 读取目标文件已有的块体(`dno -> 保留块`),并带回容器布局。
    ///
    /// 官方 `SAVE[FILE]` 是**更新已有容器**:本次未预约的旧块仍然写回。
    /// 证据:`es_textkidoku.yst` 的 `INFO.SAVE` 只预约 1001..1004,
    /// 但官方 `kidoku.sd` 仍有 `DNO=4`(上次阅读位置);若从零重建,
    /// 官方读档在 `es_textkidoku.yst:477` 报 `LOAD[DNO]` 不存在。
    ///
    /// 只有目标文件**不存在**才静默返回空表;读/解析失败返回诊断,由调用方
    /// 挂号后走“从零重建”。不把失败升级成 SAVE 失败——旧档格式不合时
    /// 让游戏继续能存(代价是旧块不保留),可玩性优先。
    fn existing_blocks(
        &self,
        path: &Path,
    ) -> Result<(Option<yu_format::yssd::YssdLayout>, BTreeMap<u32, PreservedBlock>), Diag> {
        let bytes = match self.fs.read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((None, BTreeMap::new()))
            }
            Err(e) => {
                return Err(error::recoverable(
                    code::FILE_READ,
                    format!(
                        "SAVE[FILE] 读取旧容器失败,拒绝覆盖(目标 {}): {e}",
                        path.display()
                    ),
                ));
            }
        };
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"existing").map_err(|d| {
            error::recoverable(
                code::CONTAINER,
                format!(
                    "SAVE[FILE] 旧容器解析失败,拒绝覆盖(目标 {}): {d}",
                    path.display()
                ),
            )
        })?;
        let blocks = save
            .entries
            .iter()
            .map(|entry| {
                let block = match &entry.raw {
                    // 旧式记录:载荷未压缩,原样保留(btype/strict/var 也照抄)。
                    Some(raw) => PreservedBlock::Legacy {
                        btype: entry.btype,
                        strict: entry.strict,
                        var_id: entry.var_id,
                        raw: raw.clone(),
                    },
                    None => {
                        let mut body = Vec::with_capacity(12 + entry.compressed.len());
                        body.push(entry.btype);
                        body.push(entry.strict);
                        body.extend_from_slice(&entry.var_id.to_le_bytes());
                        body.extend_from_slice(
                            &u32::try_from(entry.compressed.len())
                                .unwrap_or(u32::MAX)
                                .to_le_bytes(),
                        );
                        body.extend_from_slice(&entry.ulen.to_le_bytes());
                        body.extend_from_slice(&entry.compressed);
                        PreservedBlock::Modern(body)
                    }
                };
                (entry.dno, block)
            })
            .collect();
        Ok((Some(save.layout), blocks))
    }

    /// 玩家存档文件名(`save*.sd`)判定,只用于 `MEM=99999` 消费时机留痕。
    fn is_player_save_name(file: &str) -> bool {
        let stem = file.strip_suffix(".sd").unwrap_or(file);
        stem.to_ascii_lowercase().starts_with("save")
    }

    /// 按预约表构造 YSSD 容器(文件存档与内存槽共用同一序列化)。
    ///
    /// 版本选择:宿主注入常量 → 盘上学到的版本 → 目标文件版本 →
    /// 压缩层默认(最后一级留 verbose 诊断,标明是兜底不是取证)。
    ///
    /// 图像块布局/var_id 策略来自 [`crate::profile`](版本档案表);未知版本
    /// 跳过图像块并通过 `diags` 返回挂号,**变量块照常序列化**。诊断由
    /// 调用方在目标落定后统一 `push_diag`,保持与旧 `flush` 相同的时序。
    fn build_container(
        &mut self,
        target_layout: Option<yu_format::yssd::YssdLayout>,
        target_version: Option<u32>,
        source: &str,
        diags: &mut Vec<Diag>,
        preserved: BTreeMap<u32, PreservedBlock>,
        mem_pack_block: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Diag> {
        let codec = self.block_codec.unwrap_or_default();
        let version = match self
            .container_version
            .or(self.learned_version)
            .or(target_version)
        {
            Some(version) => version,
            None => {
                let version = codec.default_container_version();
                self.push_diag(error::verbose(
                    code::CONTAINER,
                    format!(
                        "{source}: 无可参照的 .sd 与官方 exe 常量,容器版本按 \
                         {} 压缩层兜底为 {version:#x}",
                        codec.as_str()
                    ),
                ));
                version
            }
        };
        let layout = self
            .container_layout
            .or(target_layout)
            .or(self.learned_layout)
            .unwrap_or(yu_format::yssd::YssdLayout::Modern);
        if layout == yu_format::yssd::YssdLayout::Legacy {
            return self.build_legacy_container(
                version,
                source,
                diags,
                preserved,
                mem_pack_block,
            );
        }
        let mut writer = yu_format::yssd::YssdWriter::new(version);
        // 压缩层沿用同目录存档(0.495 = zlib;0.481 商业包 = Snappy);
        // 还没见过任何存档时用 zlib,与 0.495 官方产物逐字节一致。
        // 版本相关写盘策略的**唯一来源**是 `profile` 表:
        // 图像块布局(0.479 = A1536/w·h@+0x70;0.474/0.495/0.481 系 =
        // A1600/w·h@+0x78)与块类型 0 的 var_id 策略。官方 0.479 LOAD 会
        // 硬校验 A==0x600,写错布局的缩略图会让整份存档被拒收。
        // 未取证版本不猜:跳过图像块并挂号,变量块照常落盘。
        let save_profile = crate::profile::profile_for(version);
        // v555 与 0.495 共用 `0x1E0`,语义层可覆盖为 A=1680/+0x88;
        // 其余版本继续按容器版本档案(0.479=A1536,0.495/0.481=A1600)。
        // 优先级只维护在 `effective_image_layout` 一处。
        let image_layout = self.effective_image_layout(version);
        let btype0_var_id = self
            .learned_btype0_var_id
            .or_else(|| save_profile.map(|p| p.btype0_var_id));
        // 先放旧块,预约块随后覆盖同 DNO;这是官方 `SAVE[FILE]` 的更新语义。
        // 旧块体按值移动,不再逐块 clone,大存档重写少一轮整块拷贝。
        for (dno, block) in preserved {
            match block {
                PreservedBlock::Modern(body) => writer.set_block(dno, body),
                PreservedBlock::Legacy { .. } => diags.push(error::verbose(
                    code::CONTAINER,
                    format!(
                        "{source} DNO={dno}: 旧文件是旧式记录容器而本次按现代块表写,跳过该块"
                    ),
                )),
            }
        }
        for fact in self.reservations.values() {
            match fact.btype {
                0 => {
                    let Some(snap) = &fact.snap else { continue };
                    let payload = snapshot_payload(snap)?;
                    // 块类型 0 的 var_id 按版本档案:0.479 官方写 0,
                    // 0.495 系写实际变量 id(真实存档逐块对照)。
                    // LOAD 不消费该字段,但对齐后与官方产物同形。
                    // 未取证版本保守写实际 id(不丢信息,官方 LOAD 仍忽略)。
                    let var_id = match btype0_var_id {
                        Some(crate::profile::Btype0VarId::Zero) => 0,
                        _ => fact.var_id,
                    };
                    writer.set_block(
                        fact.dno,
                        yu_format::yssd::encode_block_body_with(
                            codec,
                            0,
                            1,
                            var_id,
                            &payload.to_bytes(),
                        ),
                    );
                }
                2 => {
                    let mut raws = Vec::with_capacity(fact.subs.len());
                    for (var_id, snap) in &fact.subs {
                        let payload = snapshot_payload(snap)?;
                        raws.push((*var_id, payload.to_bytes()));
                    }
                    let subs: Vec<yu_format::yssd::YssdSubBlockRaw<'_>> = raws
                        .iter()
                        .map(|(var_id, raw)| yu_format::yssd::YssdSubBlockRaw {
                            var_id: *var_id,
                            raw,
                        })
                        .collect();
                    writer.set_block(
                        fact.dno,
                        yu_format::yssd::encode_multi_body_with(codec, &subs),
                    );
                }
                1 => {
                    let Some(image) = &fact.image else { continue };
                    let Some(layout) = image_layout else {
                        diags.push(error::recoverable(
                            code::IMAGE_LAYOUT,
                            format!(
                                "{source} DNO={}: 容器版本 {version:#x} 的图像块 \
                                 描述符布局未取证,跳过该缩略图块(变量块照常写盘)",
                                fact.dno
                            ),
                        ));
                        continue;
                    };
                    let raw = crate::image_block::encode(image, layout);
                    // v555 缩略图块固定 zlib level 9(`78 da`),与容器
                    // 变量块的 Snappy 层相互独立;官方样本逐字节验证。
                    let body = if layout.is_v555() {
                        yu_format::yssd::encode_block_body_zlib9(1, 1, 0, &raw)
                    } else {
                        yu_format::yssd::encode_block_body_with(codec, 1, 1, 0, &raw)
                    };
                    writer.set_block(fact.dno, body);
                }
                other => {
                    return Err(error::recoverable(
                        code::INTERNAL,
                        format!("未知预约块类型 {other}"),
                    ));
                }
            }
        }
        if let Some(body) = mem_pack_block {
            writer.set_block(1024, body);
        }
        Ok(writer.build())
    }

    /// 旧式记录容器(0.263 布局)的写盘路径。
    ///
    /// 保留块原样重放;预约的变量块写成 `id + 0/0/0 + YssdValue`(官方
    /// 三份系统存档的 btype/strict/var 全为 0)。图像块与多变量块在
    /// 0.263 的载荷布局未取证(手上没有官方玩家存档),跳过并挂号;
    /// 变量块照常落盘,先保证存/读档闭环不静默丢数据。
    fn build_legacy_container(
        &mut self,
        version: u32,
        source: &str,
        diags: &mut Vec<Diag>,
        preserved: BTreeMap<u32, PreservedBlock>,
        mem_pack_block: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, Diag> {
        let mut writer = yu_format::yssd::YssdLegacyWriter::new(version);
        for (dno, block) in preserved {
            match block {
                PreservedBlock::Legacy {
                    btype,
                    strict,
                    var_id,
                    raw,
                } => writer.set_block(dno, btype, strict, var_id, raw),
                PreservedBlock::Modern(_) => diags.push(error::verbose(
                    code::CONTAINER,
                    format!(
                        "{source} DNO={dno}: 旧文件是现代块表而本次按旧式记录写,跳过该块"
                    ),
                )),
            }
        }
        for fact in self.reservations.values() {
            match fact.btype {
                0 => {
                    let Some(snap) = &fact.snap else { continue };
                    let payload = snapshot_payload(snap)?;
                    writer.set_block(fact.dno, 0, 0, 0, payload.to_bytes());
                }
                1 => {
                    let Some(image) = &fact.image else { continue };
                    let Some(layout) = self.effective_image_layout(version) else {
                        diags.push(error::recoverable(
                            code::IMAGE_LAYOUT,
                            format!(
                                "{source} DNO={}: 旧式容器(0.263)容器版本 {version:#x} \
                                 的图像块布局未取证,跳过该缩略图块(变量块照常写盘)",
                                fact.dno
                            ),
                        ));
                        continue;
                    };
                    // 旧式记录载荷不压缩:直接把 `[A][B][描述符][BGRA]` 写进记录。
                    writer.set_block(
                        fact.dno,
                        1,
                        0,
                        0,
                        crate::image_block::encode(image, layout),
                    );
                }
                2 => diags.push(error::recoverable(
                    code::CONTAINER,
                    format!(
                        "{source} DNO={}: 旧式容器(0.263)的多变量块(btype 2)布局未取证,\
                         跳过该块",
                        fact.dno
                    ),
                )),
                other => {
                    return Err(error::recoverable(
                        code::INTERNAL,
                        format!("未知预约块类型 {other}"),
                    ));
                }
            }
        }
        if mem_pack_block.is_some() {
            diags.push(error::verbose(
                code::CONTAINER,
                format!("{source}: 旧式容器(0.263)无 SAVE[MEM=99999] 内存包,忽略该块"),
            ));
        }
        Ok(writer.build())
    }

    /// `SAVEEND[]`:丢弃全部未刷盘预约(REA `0x44e1a0`;官方 flush 不清,
    /// 语料每次刷盘后显式 SAVEEND)。
    pub fn save_end(&mut self) {
        self.saveend_calls += 1;
        self.reservations.clear();
        self.staged_dnos.clear();
        self.staged_blocks.clear();
        // 官方 `FUN_00469ac0(-1)` 连块缓冲一起释放:未冲刷的 500 槽包
        // 也在这里丢弃,不能留到下一次 SAVE[FILE]。
        self.mem_pack_pending = false;
        self.packed_mem = None;
    }

    /// `LOAD[FILE DNO=n]`:读一块恢复数据(容器解析;写回归 VM)。
    ///
    /// 块类型 0 → 单项(`var = None`,写调用方 `LET` 目标);块类型 2 →
    /// 逐子块按块内 var_id 恢复(REA `0x447460..`,不读 `LET`/`G_*`);
    /// 块类型 1 = 配置块,段内语义未逆向 ⇒ 不解释(DIV-RT-012/B13)。
    pub fn load_block(&mut self, file: &str, dno: u32) -> Result<LoadedBlock, Diag> {
        self.load_calls += 1;
        let path = self.confined_path(file)?;
        let bytes = self.read_save_file(file, &path)?;
        self.decode_block(&bytes, file.as_bytes(), &format!("LOAD[FILE={file}"), dno)
    }

    /// `LOAD[MEM=n DNO=k]`:从内存槽读一块(REA 555 `0x4447c8`:校验
    /// `YSSD` 魔数 + 版本 `0x1e0` 后按与文件存档相同的块表恢复)。
    ///
    /// 校验与解码走 [`Self::decode_block`],与 [`Self::load_block`] 逐字节
    /// 同路径;差别只在容器来源。
    pub fn load_block_mem(&mut self, slot: u32, dno: u32) -> Result<LoadedBlock, Diag> {
        self.load_calls += 1;
        let bytes = self.mem_slots.get(&slot).ok_or_else(|| {
            error::recoverable(
                code::MEM_MISSING,
                format!("LOAD[MEM={slot}] 内存槽不存在(先 SAVE[MEM={slot}])"),
            )
        })?;
        let origin = format!("mem[{slot}]");
        self.decode_block(
            bytes,
            origin.as_bytes(),
            &format!("LOAD[MEM={slot}"),
            dno,
        )
    }

    fn read_save_file(&self, file: &str, path: &Path) -> Result<Vec<u8>, Diag> {
        match self.fs.read(path) {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(error::recoverable(
                code::FILE_MISSING,
                format!("LOAD 目标不存在: {file}"),
            )),
            Err(e) => Err(error::recoverable(
                code::FILE_READ,
                format!("LOAD 读取失败: {file}: {e}"),
            )),
        }
    }

    /// 容器 → 块(文件与内存来源共用)。
    ///
    /// `source` 是命令标签**不含末尾 `]`** 的前缀(`LOAD[FILE=x` /
    /// `LOAD[MEM=3`):三种诊断的括号位置不同(解析/缺块把 `]` 放 DNO 前,
    /// 块类型错误把 DNO 裹进方括号),这样能逐字保持旧 `LOAD[FILE]` 文案。
    fn decode_block(
        &self,
        bytes: &[u8],
        origin: &[u8],
        source: &str,
        dno: u32,
    ) -> Result<LoadedBlock, Diag> {
        let save = yu_format::yssd::YssdSave::parse(bytes, origin)
            .map_err(|d| error::recoverable(code::CONTAINER, format!("{source}] {d}")))?;
        let Some(entry) = save.entry(dno) else {
            return Err(error::recoverable(
                code::FILE_MISSING,
                format!(
                    "{source}] DNO={dno} 不在容器(共 {} 块)",
                    save.entries.len()
                ),
            ));
        };
        match entry.btype {
            0 => {
                let raw = entry
                    .decompress(origin)
                    .map_err(|d| error::recoverable(code::CONTAINER, format!("{d}")))?;
                let value = yu_format::yssd::YssdValue::parse(&raw, origin, dno)
                    .map_err(|d| error::recoverable(code::CONTAINER, format!("{d}")))?;
                Ok(LoadedBlock {
                    vars: vec![LoadedVar {
                        var: None,
                        snap: payload_to_snapshot(&value, origin, dno)?,
                    }],
                })
            }
            2 => {
                let subs = yu_format::yssd::parse_multi_payload(&entry.compressed, origin, dno)
                    .map_err(|d| error::recoverable(code::CONTAINER, format!("{d}")))?;
                let mut vars = Vec::with_capacity(subs.len());
                for sub in &subs {
                    let sraw = sub
                        .decompress(origin, dno)
                        .map_err(|d| error::recoverable(code::CONTAINER, format!("{d}")))?;
                    let value = yu_format::yssd::YssdValue::parse(&sraw, origin, dno)
                        .map_err(|d| error::recoverable(code::CONTAINER, format!("{d}")))?;
                    vars.push(LoadedVar {
                        var: Some(VarRef::new(space_for(value.ty), sub.var_id)),
                        snap: payload_to_snapshot(&value, origin, dno)?,
                    });
                }
                Ok(LoadedBlock { vars })
            }
            1 => Err(error::recoverable(
                code::COMMAND_UNIMPLEMENTED,
                format!("{source} DNO={dno}] 配置块(btype 1)不解释(DIV-RT-012/B13)"),
            )),
            other => Err(error::recoverable(
                code::CONTAINER,
                format!("{source} DNO={dno}] 未知块类型 {other}"),
            )),
        }
    }

    /// `LOAD[FILE DNO=n ID=图层]`:读回图像块(btype 1)。
    ///
    /// 载荷格式见 [`crate::image_block`];读取端同时接受 0.495 与 0.479 的
    /// 描述符布局(以 A 段长度做版本指纹 + `w*h*4 == B` 自证):
    /// 0.479 官方读取端校验首 u32 是 `0x600`、w/h 在 `+0x70`
    /// (`FUN_00440490` 0x440894..);0.495 是 `0x640`、`+0x78`。
    pub fn load_image(
        &mut self,
        file: &str,
        dno: u32,
    ) -> Result<yu_rt::event::CapturedImage, Diag> {
        self.load_calls += 1;
        let path = self.confined_path(file)?;
        let bytes = self.read_save_file(file, &path)?;
        self.decode_image(&bytes, file.as_bytes(), &format!("LOAD[FILE={file}"), dno)
    }

    /// `LOAD[MEM=n DNO=k ID=图层]`:从内存槽读图像块。
    pub fn load_image_mem(
        &mut self,
        slot: u32,
        dno: u32,
    ) -> Result<yu_rt::event::CapturedImage, Diag> {
        self.load_calls += 1;
        let bytes = self.mem_slots.get(&slot).ok_or_else(|| {
            error::recoverable(
                code::MEM_MISSING,
                format!("LOAD[MEM={slot}] 内存槽不存在(先 SAVE[MEM={slot}])"),
            )
        })?;
        let origin = format!("mem[{slot}]");
        self.decode_image(
            bytes,
            origin.as_bytes(),
            &format!("LOAD[MEM={slot}"),
            dno,
        )
    }

    /// 容器 → 图像块(文件与内存来源共用;`source` 约定同
    /// [`Self::decode_block`])。
    fn decode_image(
        &self,
        bytes: &[u8],
        origin: &[u8],
        source: &str,
        dno: u32,
    ) -> Result<yu_rt::event::CapturedImage, Diag> {
        let save = yu_format::yssd::YssdSave::parse(bytes, origin)
            .map_err(|d| error::recoverable(code::CONTAINER, format!("{source}] {d}")))?;
        let Some(entry) = save.entry(dno) else {
            return Err(error::recoverable(
                code::FILE_MISSING,
                format!("{source}] DNO={dno} 不在容器"),
            ));
        };
        if entry.btype != 1 {
            return Err(error::recoverable(
                code::CONTAINER,
                format!(
                    "{source} DNO={dno}] 不是图像块(btype={})",
                    entry.btype
                ),
            ));
        }
        let raw = entry
            .decompress(origin)
            .map_err(|d| error::recoverable(code::CONTAINER, format!("{d}")))?;
        crate::image_block::decode(&raw).map_err(|detail| {
            error::recoverable(
                code::IMAGE_SHAPE,
                format!("{source} DNO={dno}] 图像块解析失败: {detail}"),
            )
        })
    }

    /// `FILEACT`:手册 `file/fileact.html`。已实现 COPY / DELETE(FILE 存档
    /// 或 FOLDER 空文件夹);EXEC 拒绝;图层导出(BMP/PNG/JPG+ID)仍缺,
    /// 需 gfx 提供图层像素导出面。
    fn apply_fileact(&mut self, frame: u64, args: &[(String, &Value)]) {
        let mut file: Option<String> = None;
        let mut file2: Option<String> = None;
        let mut folder: Option<String> = None;
        let mut copy = false;
        let mut delete = false;
        let mut exec = false;
        let mut layer_export = false;
        for (name, value) in args {
            let flag = |v: &Value| v.as_int().map(|n| n != 0).unwrap_or(false);
            match name.as_str() {
                "FILE" => {
                    if let Value::Str(bytes) = value {
                        file = Some(decode_name(bytes));
                    }
                }
                "FILE2" => {
                    if let Value::Str(bytes) = value {
                        file2 = Some(decode_name(bytes));
                    }
                }
                "FOLDER" => {
                    if let Value::Str(bytes) = value {
                        folder = Some(decode_name(bytes));
                    }
                }
                "COPY" => copy = flag(value),
                "DELETE" => delete = flag(value),
                "EXEC" => {
                    exec = flag(value);
                }
                "ID" | "BMP" | "PNG" | "JPG" => layer_export = layer_export || flag(value),
                "PARAM" | "SET" => {}
                _ => {}
            }
        }
        if layer_export {
            self.push_diag(error::at_command(
                error::unimplemented(
                    code::COMMAND_UNIMPLEMENTED,
                    "FILEACT 图层导出(ID/BMP/PNG/JPG)未实现(需 gfx 图层像素导出面)".to_string(),
                ),
                frame,
                "FILEACT",
            ));
        }
        if exec {
            // 宿主安全策略,不是「未实现」:官方 Win32 exe 会启动子进程,
            // v555 更新检查就靠 FILEACT[EXEC] 拉起 updchk;内核明确拒绝
            // 执行外部程序(docs/divergences/DIV-SV-EXEC-host-policy.md)。
            // 用 Info 留痕:默认可见,但不再污染 Unimplemented 台账。
            self.push_diag(error::at_command(
                error::info(
                    code::EXEC_REFUSED,
                    "FILEACT[EXEC] 宿主安全策略拒绝外部程序(官方会启动子进程;本内核不执行 EXE)".to_string(),
                ),
                frame,
                "FILEACT",
            ));
        }
        if copy {
            self.fileact_copy(frame, file.as_deref(), file2.as_deref());
        }
        if delete {
            if let Some(folder) = folder.filter(|_| file.is_none()) {
                self.fileact_delete_dir(frame, &folder);
            } else {
                self.fileact_delete_file(frame, file.as_deref());
            }
        }
    }

    fn fileact_copy(&mut self, frame: u64, file: Option<&str>, file2: Option<&str>) {
        let (Some(from), Some(to)) = (file, file2) else {
            self.push_diag(error::at_command(
                error::recoverable(code::ARG_MISSING, "FILEACT[COPY] 需要 FILE 与 FILE2"),
                frame,
                "FILEACT",
            ));
            return;
        };
        if !self.writable {
            self.push_diag(error::at_command(
                error::recoverable(
                    code::WRITE_REFUSED,
                    format!("FILEACT[COPY {from} -> {to}] 拒绝:当前 save 根为只读观察模式"),
                ),
                frame,
                "FILEACT",
            ));
            return;
        }
        let (src, dst) = match (self.confined_path(from), self.confined_path(to)) {
            (Ok(s), Ok(d)) => (s, d),
            (Err(d), _) | (_, Err(d)) => {
                self.push_diag(error::at_command(d, frame, "FILEACT"));
                return;
            }
        };
        match self.fs.copy(&src, &dst) {
            Ok(n) => {
                self.refresh_slots();
                self.push_diag(error::at_command(
                    error::info(
                        code::COMMAND_UNIMPLEMENTED,
                        format!("FILEACT[COPY] {from} -> {to}({n}B)"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.push_diag(error::at_command(
                    error::recoverable(
                        code::FILE_MISSING,
                        format!("FILEACT[COPY] 源不存在: {from}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
            Err(e) => {
                self.push_diag(error::at_command(
                    error::recoverable(
                        code::FILE_WRITE,
                        format!("FILEACT[COPY] 失败: {from} -> {to}: {e}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
        }
    }

    fn fileact_delete_file(&mut self, frame: u64, file: Option<&str>) {
        let Some(file) = file else {
            self.push_diag(error::at_command(
                error::recoverable(code::ARG_MISSING, "FILEACT[DELETE] 缺 FILE"),
                frame,
                "FILEACT",
            ));
            return;
        };
        if !self.writable {
            self.push_diag(error::at_command(
                error::recoverable(
                    code::WRITE_REFUSED,
                    format!("FILEACT[DELETE {file}] 拒绝:当前 save 根为只读观察模式"),
                ),
                frame,
                "FILEACT",
            ));
            return;
        }
        let path = match self.confined_path(file) {
            Ok(path) => path,
            Err(diag) => {
                self.push_diag(error::at_command(diag, frame, "FILEACT"));
                return;
            }
        };
        match self.fs.remove_file(&path) {
            Ok(()) => {
                self.refresh_slots();
                self.push_diag(error::at_command(
                    error::info(code::FILE_DELETED, format!("FILEACT[DELETE] 已删 {file}")),
                    frame,
                    "FILEACT",
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 幂等删除:后置条件「该文件不存在」已成立。
                // 脚本 `es_SaveLoad.yst:417` 的注释是「上書き保存でなく
                // 新規保存にする」—— 它在**每次保存前**无条件删旧槽,
                // 首次保存时目标本就不存在,属正常路径而非故障。
                self.push_diag(error::at_command(
                    error::verbose(
                        code::FILE_MISSING,
                        format!("FILEACT[DELETE] 目标本就不存在(幂等): {file}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
            Err(e) => {
                self.push_diag(error::at_command(
                    error::recoverable(
                        code::FILE_WRITE,
                        format!("FILEACT[DELETE] 失败: {file}: {e}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
        }
    }

    fn fileact_delete_dir(&mut self, frame: u64, folder: &str) {
        if !self.writable {
            self.push_diag(error::at_command(
                error::recoverable(
                    code::WRITE_REFUSED,
                    format!("FILEACT[DELETE FOLDER {folder}] 拒绝:当前 save 根为只读观察模式"),
                ),
                frame,
                "FILEACT",
            ));
            return;
        }
        let path = match self.confined_path(folder) {
            Ok(path) => path,
            Err(diag) => {
                self.push_diag(error::at_command(diag, frame, "FILEACT"));
                return;
            }
        };
        // 手册:只删**空**文件夹;非空由 remove_dir 原生失败,不递归。
        match self.fs.remove_dir(&path) {
            Ok(()) => {
                self.push_diag(error::at_command(
                    error::info(
                        code::FILE_DELETED,
                        format!("FILEACT[DELETE] 已删空文件夹 {folder}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.push_diag(error::at_command(
                    error::recoverable(
                        code::FILE_MISSING,
                        format!("FILEACT[DELETE] 文件夹不存在: {folder}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
            Err(e) => {
                self.push_diag(error::at_command(
                    error::recoverable(
                        code::FILE_WRITE,
                        format!("FILEACT[DELETE] 文件夹失败(仅空文件夹): {folder}: {e}"),
                    ),
                    frame,
                    "FILEACT",
                ));
            }
        }
    }

    /// 把路径名解析成安全绝对路径:越出 save 根/含 `..` 一律
    /// `sv.path.escape`(安全拒绝;契约文档 §5「宿主必须自己做路径归一化
    /// 与越界检查」)。
    ///
    /// **接受 save 根内的绝对路径**:脚本用 `$es.SAVEPATH = $_SAVE_PATH`
    /// (宿主注入的 save 目录绝对路径)拼文件名,`es_First.yst:30` 的
    /// `FILEACT[CREATE=1 FOLDER=$es.SAVEPATH]` 与 `es_SaveLoad.yst` 的
    /// 删除/复制都直接传这个绝对前缀。旧实现见绝对路径即拒,把合法调用
    /// 误判成越界(演出1 实测 2 条)。真正的安全边界仍是「不得越出 save 根」。
    fn confined_path(&self, name: &str) -> Result<PathBuf, Diag> {
        if name.is_empty() {
            return Err(error::recoverable(code::ARG_MISSING, "路径名为空"));
        }
        let raw = Path::new(name);
        // 绝对路径:只做越界校验(必须在 save 根内)。
        if raw.is_absolute() {
            for comp in raw.components() {
                if matches!(comp, std::path::Component::ParentDir) {
                    return Err(error::recoverable(
                        code::PATH_ESCAPE,
                        format!("路径含 `..`: {name}"),
                    ));
                }
            }
            // 脚本里的绝对前缀来自宿主注入的 `$_SAVE_PATH`,是
            // **CP932 投影**(不可表示字符已写成 `?`,见
            // `Codec::encode_lossy`)。含中文的工程根因此与真实 Unicode
            // 根不相等;先按投影匹配,再把相对部分接回真实根做实际 I/O。
            let visible_root = script_visible_root(&self.root);
            let (target, lexical_ok) = if raw == visible_root.as_path()
                || raw.starts_with(&visible_root)
            {
                let rel = raw.strip_prefix(&visible_root).unwrap_or(Path::new(""));
                let target = self.root.join(rel);
                let ok = target == self.root || target.starts_with(&self.root);
                (target, ok)
            } else {
                let ok = raw == self.root.as_path() || raw.starts_with(&self.root);
                (raw.to_path_buf(), ok)
            };
            // 目标可能尚不存在(`FILEACT[CREATE=1 FOLDER=...]` 建目录、
            // 新建存档文件),`canonicalize` 会失败 —— 此时退化为**词法**
            // 前缀校验。
            //
            // 判据只能是目标等于 save 根、或位于其下;不能反写
            // `root.starts_with(raw)` —— 那会放行 save 根的**祖先**
            // (`D:/.../project-eris` 之于 `.../project-eris/save`),
            // 等于允许脚本从上层目录读删。
            let (Some(root), Some(resolved)) = (
                self.fs.canonicalize(&self.root),
                self.fs.canonicalize(&target),
            ) else {
                return if lexical_ok {
                    Ok(target)
                } else {
                    Err(error::recoverable(
                        code::PATH_ESCAPE,
                        format!("绝对路径不在 save 根内: {name}"),
                    ))
                };
            };
            return if resolved.starts_with(&root) {
                Ok(resolved)
            } else {
                Err(error::recoverable(
                    code::PATH_ESCAPE,
                    format!("目标解析后越出 save 根: {name}"),
                ))
            };
        }
        // 相对形式:官方 CWD = 工程根。0.263 读档脚本实测用
        // `save/saveNNN.sd`(不带 `$_SAVE_PATH` 前缀);系统存档用裸文件名
        // (`gsd.sd`/`kidoku.sd`)。两种都接到**真实 save 根**:
        // `save/` 前缀去掉(它只是工程根下的官方目录名,`--save-root`
        // 重定向后真实根可能在别处),其余相对名直接落根。
        let mut normalized = name.replace('\\', "/");
        // 重复分隔符按 Windows 语义折叠(`save//x` = `save/x`),脚本拼接
        // 多一个分隔符不应被判越界;前导 `//`(UNC)折叠后仍是 `/x`,会被
        // 下面的根相对检查拒绝。
        while normalized.contains("//") {
            normalized = normalized.replace("//", "/");
        }
        let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
        let rel = normalized.strip_prefix("save/").unwrap_or(normalized);
        if rel.is_empty() {
            return Err(error::recoverable(code::ARG_MISSING, "路径名为空"));
        }
        if rel.split('/').any(|c| c == "..") {
            return Err(error::recoverable(
                code::PATH_ESCAPE,
                format!("路径含 `..`: {name}"),
            ));
        }
        // `Path::join` 遇到绝对路径会**替换**根:盘符(`C:/x`)、根相对
        // (`/x`)、UNC(`//server/share`)都能逃出 save 根;目标不存在时
        // 下面的 canonicalize 兜底也不会执行。写盘(SAVE)会在根外建文件,
        // 必须在这里拒绝。`:` 只在 Windows 上是盘符语法;Unix 文件名
        // 可以合法含 `:`。
        if rel.starts_with('/') || (cfg!(windows) && rel.contains(':')) {
            return Err(error::recoverable(
                code::PATH_ESCAPE,
                format!("路径是绝对/带盘符形式,拒绝: {name}"),
            ));
        }
        let joined = self.root.join(rel);
        let Some(resolved) = self.fs.canonicalize(&joined) else {
            // 目标不存在时退化为词法归一化(仍拒绝 `..` 分量)。
            return Ok(joined);
        };
        let Some(root) = self.fs.canonicalize(&self.root) else {
            return Err(error::recoverable(
                code::PATH_ESCAPE,
                "save 根不存在(无法核界)",
            ));
        };
        if resolved.starts_with(&root) {
            Ok(resolved)
        } else {
            Err(error::recoverable(
                code::PATH_ESCAPE,
                format!("目标解析后越出 save 根: {name}"),
            ))
        }
    }
}

/// 快照 → YSSD 值载荷(容器 `ty u32 + dims + dlen + data`;布局事实见
/// `yu-format/src/yssd.rs` `YssdValue`)。INT/FLT 每元素 8 字节,STR 逐
/// 元素 `{u32 长 + 字节}`——与官方产物一致(P4 roundtrip 自证)。
fn snapshot_payload(snap: &VarSnapshot) -> Result<yu_format::yssd::YssdValue, Diag> {
    let ty = match snap.ty {
        ElemType::Int => yu_format::yssd::YssdValueType::Int,
        ElemType::Float => yu_format::yssd::YssdValueType::Flt,
        ElemType::Str => yu_format::yssd::YssdValueType::Str,
    };
    let mut data = Vec::new();
    for value in &snap.data {
        match (snap.ty, value) {
            (ElemType::Int, Value::Int(n)) => data.extend_from_slice(&n.to_le_bytes()),
            (ElemType::Int, _) => data.extend_from_slice(&0i64.to_le_bytes()),
            (ElemType::Float, Value::Float(f)) => data.extend_from_slice(&f.to_le_bytes()),
            (ElemType::Float, _) => data.extend_from_slice(&0f64.to_le_bytes()),
            (ElemType::Str, Value::Str(bytes)) => {
                data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                data.extend_from_slice(bytes);
            }
            (ElemType::Str, _) => data.extend_from_slice(&0u32.to_le_bytes()),
        }
    }
    Ok(yu_format::yssd::YssdValue {
        ty,
        dims: snap.dims.clone(),
        data,
    })
}

/// 盘上容器版本选举(确定性)。
///
/// 优先采信**系统槽**(非 `saveNNNNN.sd`:gsd/seld/kidoku/extra/config/…):
/// 它们由官方脚本先于玩家槽写出,且被覆写时沿用原版本,最能代表官方写盘器
/// 常量;系统槽版本一致时直接采用。否则按出现次数取多数,平票取较小版本
/// (二者都只是盘上证据不足时的确定性规则)。
fn elect_version(samples: &[(String, u32)]) -> Option<u32> {
    if samples.is_empty() {
        return None;
    }
    let is_slot_save = |name: &str| {
        let bytes = name.as_bytes();
        bytes.len() == 12
            && bytes.starts_with(b"save")
            && bytes[4..9].iter().all(u8::is_ascii_digit)
            && bytes.ends_with(b".sd")
    };
    let mut system: Option<u32> = None;
    let mut system_agree = true;
    for (name, version) in samples {
        if is_slot_save(name) {
            continue;
        }
        match system {
            None => system = Some(*version),
            Some(v) if v == *version => {}
            Some(_) => {
                system_agree = false;
                break;
            }
        }
    }
    if system_agree {
        if let Some(version) = system {
            return Some(version);
        }
    }
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, version) in samples {
        *counts.entry(*version).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|&(version, count)| (count, std::cmp::Reverse(version)))
        .map(|(version, _)| version)
}

/// 已存在存档的容器版本:只读文件头 8 字节(`YSSD` + u32 版本);
/// 非 YSSD / 太短 / 打不开 ⇒ `None`(由调用方决定回退来源)。
fn container_version_of(head: &[u8]) -> Option<u32> {
    if head.len() < 8 || &head[..4] != b"YSSD" {
        return None;
    }
    Some(u32::from_le_bytes([head[4], head[5], head[6], head[7]]))
}

/// YSSD 值载荷 → 快照(容器类型 → 变量元素类型;`Value::Str` = CP932 原样)。
fn payload_to_snapshot(
    value: &yu_format::yssd::YssdValue,
    origin: &[u8],
    dno: u32,
) -> Result<VarSnapshot, Diag> {
    let ty = match value.ty {
        yu_format::yssd::YssdValueType::Int => ElemType::Int,
        yu_format::yssd::YssdValueType::Flt => ElemType::Float,
        yu_format::yssd::YssdValueType::Str => ElemType::Str,
    };
    let count = value.element_count() as usize;
    let mut data = Vec::with_capacity(count);
    match ty {
        ElemType::Int | ElemType::Float => {
            for chunk in value.data.chunks_exact(8) {
                if ty == ElemType::Int {
                    data.push(Value::Int(i64::from_le_bytes(
                        chunk.try_into().expect("8B"),
                    )));
                } else {
                    data.push(Value::Float(f64::from_le_bytes(
                        chunk.try_into().expect("8B"),
                    )));
                }
            }
        }
        ElemType::Str => {
            let mut cursor = 0usize;
            for _ in 0..count {
                let Some(head) = value.data.get(cursor..cursor + 4) else {
                    break;
                };
                let len = u32::from_le_bytes(head.try_into().expect("4B")) as usize;
                cursor += 4;
                let Some(bytes) = value.data.get(cursor..cursor + len) else {
                    break;
                };
                data.push(Value::Str(bytes.to_vec()));
                cursor += len;
            }
        }
    }
    if data.len() != count {
        return Err(error::recoverable(
            code::CONTAINER,
            format!(
                "DNO={dno}({}):元素数不符,解出 {}",
                String::from_utf8_lossy(origin),
                count
            ),
        ));
    }
    Ok(VarSnapshot {
        ty,
        dims: value.dims.clone(),
        data,
    })
}

/// 容器值类型 → 变量空间(数值 = `@`,字符串 = `$`;旧式空间由 VM 的
/// `canonical_var` 按 id 声明归一化,DIV-RT-017)。
fn space_for(ty: yu_format::yssd::YssdValueType) -> VarSpace {
    match ty {
        yu_format::yssd::YssdValueType::Int | yu_format::yssd::YssdValueType::Flt => VarSpace::At,
        yu_format::yssd::YssdValueType::Str => VarSpace::Dollar,
    }
}

/// CP932 文件名解码(事件里的 `Value::Str` 字节;失败按 lossy,不影响
/// 后续路径拒绝)。
fn decode_name(bytes: &[u8]) -> String {
    match yu_format::Codec::Cp932.decode(bytes, b"save-name") {
        Ok(text) => text,
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `FILEACT[EXEC]` 是宿主安全策略,不是 Unimplemented:官方 Win32
    /// 会启动子进程(v555 更新检查 updchk),内核拒绝,只留 Info。
    #[test]
    fn fileact_exec_is_host_policy_info() {
        let mut state = SaveState::new("target/tmp/sv-exec-info", false);
        let flag = Value::Int(1);
        state.apply_fileact(7, &[("EXEC".to_string(), &flag)]);
        let diags = state.take_diags();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code.as_ref(), code::EXEC_REFUSED);
        assert_eq!(diags[0].severity.as_str(), "Info");
        assert!(diags[0].detail.contains("宿主安全策略"), "{}", diags[0].detail);
    }

    fn int_snapshot(vals: &[i64], dims: &[u32]) -> VarSnapshot {
        VarSnapshot {
            ty: ElemType::Int,
            dims: dims.to_vec(),
            data: vals.iter().map(|&v| Value::Int(v)).collect(),
        }
    }

    #[test]
    fn reserve_snapshots_value_and_saveend_clears() {
        let mut state = SaveState::new("target/tmp/sv-unit-1", false);
        state
            .reserve(
                12,
                VarRef::new(VarSpace::At, 0x0a43),
                &int_snapshot(&[7, 9], &[2]),
            )
            .expect("reserve");
        assert_eq!(state.reservations_len(), 1);
        let snap = state.snapshot();
        assert_eq!(snap.reservations[0].dno, 12);
        assert_eq!(snap.reservations[0].btype, 0);
        assert_eq!(snap.reservations[0].var_id, 0x0a43);
        assert_eq!(
            snap.reservations[0].snap.as_ref().expect("snap").data,
            vec![Value::Int(7), Value::Int(9)]
        );
        assert_eq!(snap.save_calls, 1);
        // 同 DNO 重复预约 = 替换(REA 0x44c740)。
        state
            .reserve(12, VarRef::new(VarSpace::At, 1), &int_snapshot(&[1], &[]))
            .expect("reserve again");
        assert_eq!(state.reservations_len(), 1);
        assert_eq!(state.snapshot().reservations[0].var_id, 1);
        state.save_end();
        assert_eq!(state.reservations_len(), 0);
        assert_eq!(state.snapshot().saveend_calls, 1);
    }

    #[test]
    fn flush_is_refused_on_readonly_root() {
        let root = temp_root("sv-unit-2-must-not-exist");
        let mut state = SaveState::new(&root, true);
        state
            .reserve(1, VarRef::new(VarSpace::At, 5), &int_snapshot(&[5], &[]))
            .expect("reserve");
        // 只读观察根:拒绝写(语义保护;引用/值齐备,拒绝原因不再是 DIV-RT-042)。
        state.writable = false;
        let err = state.flush("n1.sd").expect_err("refused");
        assert_eq!(err.code, code::WRITE_REFUSED);
        assert!(!root.join("n1.sd").exists());
    }

    #[test]
    fn flush_writes_official_container_and_load_roundtrips() {
        let root = temp_root("sv-unit-6");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut state = SaveState::new(&root, true);
        // 空目录里没有可参照的 .sd ⇒ 显式给版本(0.495 官方产物值)。
        state.set_container_version(0x1E0);
        // int 数组 + str 标量 + 多变量组:三类各一(DNO 1/2/3)。
        state
            .reserve(
                1,
                VarRef::new(VarSpace::At, 2264),
                &int_snapshot(&[0, 6, 0], &[3]),
            )
            .expect("reserve int");
        let str_snap = VarSnapshot {
            ty: ElemType::Str,
            dims: Vec::new(),
            data: vec![Value::Str("テスト".as_bytes().to_vec())],
        };
        state
            .reserve(2, VarRef::new(VarSpace::Dollar, 1112), &str_snap)
            .expect("reserve str");
        state
            .reserve_group(3, ElemType::Int, 2, &[(1161, int_snapshot(&[1, 2], &[2]))])
            .expect("reserve group");
        state.flush("gsd-test.sd").expect("flush");
        assert!(root.join("gsd-test.sd").exists());
        // 官方 `FUN_00469ac0(-1)` 写完即释放块缓冲:下一次 SAVE[FILE]
        // 不能带走本次块。kidoku/主存档交叉污染就是靠这条挡住的。
        assert_eq!(state.reservations_len(), 0, "flush 后块快照必须释放");
        // 读回:块类型 0(写 LET 目标)+ 块类型 2(自带 var)。
        let block = state.load_block("gsd-test.sd", 1).expect("load 1");
        assert_eq!(block.vars.len(), 1);
        assert!(block.vars[0].var.is_none());
        assert_eq!(
            block.vars[0].snap.data,
            vec![Value::Int(0), Value::Int(6), Value::Int(0)]
        );
        let block = state.load_block("gsd-test.sd", 3).expect("load 3");
        assert_eq!(block.vars.len(), 1);
        assert_eq!(block.vars[0].var, Some(VarRef::new(VarSpace::At, 1161)));
        assert_eq!(block.vars[0].snap.data, vec![Value::Int(1), Value::Int(2)]);
        // 结构级:官方解析器可读,DNO/var 与预约一致。
        let bytes = std::fs::read(root.join("gsd-test.sd")).unwrap();
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"gsd-test.sd").expect("parse");
        assert_eq!(save.entries.len(), 3);
        assert_eq!(save.entry(1).expect("dno1").var_id, 2264);
        assert_eq!(save.entry(2).expect("dno2").var_id, 1112);
        assert_eq!(save.entry(3).expect("dno3").btype, 2);
        assert_eq!(save.entry(2).expect("dno2").var_id, 1112);
        state.save_end();
        assert_eq!(state.reservations_len(), 0);
    }

    /// `SAVE[FILE]` 写完必须释放块快照:否则主存档的全局块会泄漏进
    /// 下一次 `SAVE[FILE=kidoku.sd]`,官方 LOAD 时目标变量维数不符
    /// (hajiron v555 第 475 行)。
    #[test]
    fn flush_releases_blocks_before_next_file() {
        let root = temp_root("sv-flush-scope");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let mut state = SaveState::new(&root, true);
        state.set_container_version(0x1E0);
        state
            .reserve(
                5,
                VarRef::new(VarSpace::At, 1180),
                &int_snapshot(&[9, 9, 9, 9], &[2, 2]),
            )
            .expect("reserve main block");
        state.flush("main-test.sd").expect("flush main");
        assert_eq!(state.reservations_len(), 0, "flush 后块快照必须释放");

        state
            .reserve(
                1,
                VarRef::new(VarSpace::At, 6686),
                &int_snapshot(&[1, 1, 1, 1], &[4]),
            )
            .expect("reserve kidoku block");
        state.flush("kidoku-test.sd").expect("flush kidoku");

        let bytes = std::fs::read(root.join("kidoku-test.sd")).expect("read kidoku");
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"kidoku-test.sd").expect("parse");
        assert_eq!(save.entries.len(), 1, "kidoku 不能带走主存档的块");
        assert_eq!(save.entry(1).expect("dno1").var_id, 6686);

        let bytes = std::fs::read(root.join("main-test.sd")).expect("read main");
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"main-test.sd").expect("parse");
        assert_eq!(save.entries.len(), 1);
        assert_eq!(save.entry(5).expect("dno5").var_id, 1180);
    }

    #[test]
    fn load_missing_file_is_reported() {
        let mut state = SaveState::new("target/tmp/sv-unit-7", false);
        let err = state.load_block("none.sd", 1).expect_err("missing");
        assert_eq!(err.code, code::FILE_MISSING);
    }

    /// 官方 golden 结构对拍(真值层级 3;缺语料环境 = 显式报错,禁止空跑):
    /// 官方 `seld.sd` DNO=1 = `@es.SELD`(id 2264)Int[2001],本实现的
    /// load_block 必须读出同型快照。
    #[test]
    fn official_seld_block_reads_as_var_snapshot() {
        let Some(root) = std::env::var_os("YURIS_SAMPLE_ERIS_ROOT") else {
            panic!("YURIS_SAMPLE_ERIS_ROOT 未设置(缺样本环境必须显式报错)");
        };
        let path = Path::new(&root).join("save/seld.sd");
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("官方 seld.sd 不可读({e}): {}", path.display()));
        std::fs::create_dir_all(temp_root("sv-golden")).unwrap();
        std::fs::write(temp_root("sv-golden/seld.sd"), &bytes).unwrap();
        let mut state = SaveState::new(temp_root("sv-golden"), false);
        let block = state.load_block("seld.sd", 1).expect("load");
        assert_eq!(block.vars.len(), 1);
        let snap = &block.vars[0].snap;
        assert_eq!(snap.ty, ElemType::Int);
        assert_eq!(snap.dims, vec![2001]);
        assert_eq!(snap.data.len(), 2001);
        // 值域断言(活语料:seld 是选择历史,随游玩推进而变;
        // 2026-10-23 DIV-RT-003 取证时 [1]=6,2026-10-24 主人实测后已更新):
        // [0] 恒 0(占位),[1] = 最近选项号,合法域 0..=2001。
        assert_eq!(snap.data[0], Value::Int(0));
        let Value::Int(sel) = snap.data[1] else {
            panic!("seld[1] 应为 INT");
        };
        assert!((0..=2001).contains(&sel), "seld[1]={sel} 越出选项号域");
    }

    /// 旧式记录容器(0.263):布局从盘上 `.sd` 学到;>1024 的 DNO
    /// (存档界面元数据 1301..1307 / 2010)不被拒;系统存档改写真逐字节一致。
    #[test]
    fn legacy_layout_learned_from_disk_allows_high_dno_and_rewrites_exactly() {
        let root = temp_root("sv-unit-legacy");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let initial = {
            let mut data = Vec::new();
            data.extend_from_slice(&3i64.to_le_bytes());
            data.extend_from_slice(&4i64.to_le_bytes());
            let value = yu_format::yssd::YssdValue {
                ty: yu_format::yssd::YssdValueType::Int,
                dims: vec![2],
                data,
            };
            let mut writer = yu_format::yssd::YssdLegacyWriter::new(0x107);
            writer.set_block(1, 0, 0, 0, value.to_bytes());
            writer.build()
        };
        std::fs::write(root.join("gsd.sd"), &initial).unwrap();

        let mut state = SaveState::new(&root, true);
        state.refresh_slots();
        assert_eq!(
            state.container_layout(),
            yu_format::yssd::YssdLayout::Legacy
        );
        assert_eq!(state.dno_limit(), u32::MAX);

        // 无预约的改写真:旧块原样重放,逐字节一致。
        state.flush("gsd.sd").expect("rewrite gsd");
        assert_eq!(std::fs::read(root.join("gsd.sd")).unwrap(), initial);

        // 0.263 存档界面的高位元数据块号(>1024)必须能预约/写/读;
        // 缩略图块(btype 1)按旧代布局 A=0x2B0/+0x258 写,读回同像素。
        state
            .reserve(
                2010,
                VarRef::new(VarSpace::Dollar, 1112),
                &int_snapshot(&[7, 8], &[2]),
            )
            .expect("reserve dno 2010");
        let image = yu_rt::event::CapturedImage {
            width: 4,
            height: 3,
            rgba: (0..48).map(|i| (i * 5) as u8).collect(),
        };
        state.reserve_image(2, &image).expect("reserve thumb");
        state.flush("save002.sd").expect("flush legacy save");
        let bytes = std::fs::read(root.join("save002.sd")).unwrap();
        assert_eq!(&bytes[0x0c..0x10], &[0, 0, 0, 0], "旧式头 +0x0C = 0");
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"save002.sd").unwrap();
        assert_eq!(save.layout, yu_format::yssd::YssdLayout::Legacy);
        assert!(save.entry(2010).is_some(), "高位 DNO 未写入");
        assert_eq!(save.entry(2).expect("thumb").btype, 1, "缩略图块类型");
        let block = state.load_block("save002.sd", 2010).expect("load 2010");
        assert_eq!(block.vars[0].snap.dims, vec![2]);
        assert_eq!(
            block.vars[0].snap.data,
            vec![Value::Int(7), Value::Int(8)]
        );
        assert_eq!(
            state.load_image("save002.sd", 2).expect("load thumb"),
            image
        );
    }

    /// 0.289 官方存档(容器 0xC0)的静态特征:图像块 A=0x2B0/+0x258、
    /// btype 0 的 var_id 全 0。内核必须从**盘上官方产物**学到这两点,
    /// 不能按容器版本表猜(0xC0 同时横跨 0.466 的 A=0x5F0 布局)。
    #[test]
    fn official_style_save_teaches_image_layout_and_var_id() {
        let root = temp_root("sv-unit-learn-layout");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let image = yu_rt::event::CapturedImage {
            width: 2,
            height: 2,
            rgba: vec![0x40; 16],
        };
        let value = yu_format::yssd::YssdValue {
            ty: yu_format::yssd::YssdValueType::Int,
            dims: Vec::new(),
            data: 5i64.to_le_bytes().to_vec(),
        };
        let mut writer = yu_format::yssd::YssdWriter::new(0x00C0);
        writer.set_block(
            1,
            yu_format::yssd::encode_block_body(0, 1, 0, &value.to_bytes()),
        );
        writer.set_block(
            3,
            yu_format::yssd::encode_block_body(
                1,
                1,
                0,
                &crate::image_block::encode(&image, crate::image_block::LAYOUT_0292),
            ),
        );
        std::fs::write(root.join("save00001.sd"), writer.build()).unwrap();

        let mut state = SaveState::new(&root, true);
        state.refresh_slots();
        assert_eq!(
            state.effective_image_layout(0x00C0),
            Some(crate::image_block::LAYOUT_0292),
            "镜像布局应从官方存档学到,而不是用 0xC0 静态表(0x5F0)"
        );
        assert_eq!(
            state.learned_btype0_var_id,
            Some(crate::profile::Btype0VarId::Zero),
            "官方 0.289 btype0 var_id 全 0"
        );

        // 新写一块:布局与 var_id 都必须沿用官方样本。
        state
            .reserve(
                1,
                VarRef::new(VarSpace::Dollar, 1112),
                &int_snapshot(&[1], &[]),
            )
            .unwrap();
        state.reserve_image(3, &image).unwrap();
        state.flush("save00002.sd").unwrap();
        let bytes = std::fs::read(root.join("save00002.sd")).unwrap();
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"save00002.sd").unwrap();
        assert_eq!(save.entry(1).expect("dno1").var_id, 0, "var_id 策略");
        let raw = save.entry(3).expect("dno3").decompress(b"x").unwrap();
        assert_eq!(
            u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            0x2B0,
            "图像 A 段必须与官方样本一致"
        );
    }

    #[test]
    fn refresh_slots_reads_container_facts() {
        // 用 yu-format 的写路径造一个最小官方形态容器(合成,不依赖语料)。
        let payload = yu_format::yssd::YssdValue {
            ty: yu_format::yssd::YssdValueType::Int,
            dims: Vec::new(),
            data: 5i64.to_le_bytes().to_vec(),
        };
        let mut writer = yu_format::yssd::YssdWriter::new(0x1E0);
        writer.set_block(
            1,
            yu_format::yssd::encode_block_body(0, 1, 0x0a43, &payload.to_bytes()),
        );
        let bytes = writer.build();
        let root = temp_root("sv-unit-4");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("t.sd"), &bytes).unwrap();

        let mut state = SaveState::new(&root, false);
        state.refresh_slots();
        let slots: Vec<_> = state.slots().collect();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].name, "t.sd");
        assert_eq!(slots[0].blocks, 1);
        assert_eq!(slots[0].dnos.get(&1), Some(&0x0a43));
    }

    /// 合成一个最小官方形态 `.sd`(单块 DNO=1),版本由调用方指定。
    fn write_minimal_sd(path: &Path, version: u32) {
        let payload = yu_format::yssd::YssdValue {
            ty: yu_format::yssd::YssdValueType::Int,
            dims: Vec::new(),
            data: 400i64.to_le_bytes().to_vec(),
        };
        let mut writer = yu_format::yssd::YssdWriter::new(version);
        writer.set_block(
            1,
            yu_format::yssd::encode_block_body(0, 1, 0x0a43, &payload.to_bytes()),
        );
        std::fs::write(path, writer.build()).unwrap();
    }

    fn sd_version(path: &Path) -> u32 {
        let bytes = std::fs::read(path).unwrap();
        yu_format::yssd::YssdSave::parse(&bytes, b"t.sd")
            .unwrap()
            .version
    }

    /// 回归(2026-11-15):新建槽必须沿用在盘上学到的**官方写盘版本**。
    ///
    /// 旧行为把 `config.version`(工程 yscfg,0.495=0x1EF)当容器版本注入,
    /// 高于且不等于官方 LOAD 校验常量(0.495=0x1E0),导致官方弹
    /// yse 108040「セーブデータのバージョンが異なります」——我们写的存档
    /// 官方读不了。盘上系统槽(gsd/seld/…)的版本才是官方事实。
    #[test]
    fn new_slot_uses_learned_official_version() {
        let root = temp_root("sv-learned-version");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_minimal_sd(&root.join("gsd.sd"), 0x138);

        let mut state = SaveState::new(&root, true);
        state.refresh_slots();
        assert_eq!(state.container_version(), Some(0x138));
        state
            .reserve(1, VarRef::new(VarSpace::At, 1), &int_snapshot(&[400], &[]))
            .expect("reserve");
        state.flush("save00002.sd").expect("flush");
        assert_eq!(sd_version(&root.join("save00002.sd")), 0x138);
    }

    /// 混合目录:本引擎旧产物(`saveNNNNN.sd` = 0x1DA)不能污染系统槽
    /// 提供的官方版本证据。
    #[test]
    fn system_slot_version_beats_poisoned_player_slot() {
        let root = temp_root("sv-learned-system");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_minimal_sd(&root.join("gsd.sd"), 0x138);
        write_minimal_sd(&root.join("save00002.sd"), 0x1DA);

        let mut state = SaveState::new(&root, true);
        state.refresh_slots();
        assert_eq!(state.container_version(), Some(0x138));
        state
            .reserve(1, VarRef::new(VarSpace::At, 1), &int_snapshot(&[1], &[]))
            .expect("reserve");
        state.flush("save00003.sd").expect("flush");
        assert_eq!(sd_version(&root.join("save00003.sd")), 0x138);
    }

    /// 空目录 + 无官方 exe 常量:按压缩层取现代默认(0.495 = 0x1E0,
    /// 0.481 Snappy = 0x1E1),并在诊断里明确这是兜底、不是取证。
    #[test]
    fn empty_dir_falls_back_to_codec_default_version() {
        for (tag, codec, want) in [
            ("sv-default-zlib", yu_format::yssd::BlockCodec::Zlib, 0x1E0),
            (
                "sv-default-snappy",
                yu_format::yssd::BlockCodec::Snappy,
                0x1E1,
            ),
        ] {
            let root = temp_root(tag);
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let mut state = SaveState::new(&root, true);
            state.set_block_codec(codec);
            state
                .reserve(1, VarRef::new(VarSpace::At, 1), &int_snapshot(&[7], &[]))
                .expect("reserve");
            state.flush("save00001.sd").expect("flush");
            assert_eq!(sd_version(&root.join("save00001.sd")), want);
            assert!(
                state.take_diags().iter().any(|d| d.detail.contains("兜底")),
                "兜底版本必须留诊断"
            );
        }
    }

    /// 宿主注入的官方 exe 常量优先级最高:即使盘上旧产物是别的版本,
    /// 覆写/新建都按官方常量写(否则官方永远读不回混合目录)。
    #[test]
    fn injected_official_version_wins_over_learned() {
        let root = temp_root("sv-injected-version");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_minimal_sd(&root.join("gsd.sd"), 0x1DA);

        let mut state = SaveState::new(&root, true);
        state.set_container_version(0x138);
        state.refresh_slots();
        state
            .reserve(1, VarRef::new(VarSpace::At, 1), &int_snapshot(&[1], &[]))
            .expect("reserve");
        state.flush("save00002.sd").expect("flush");
        assert_eq!(sd_version(&root.join("save00002.sd")), 0x138);
    }

    #[test]
    fn confined_path_rejects_escape() {
        let state = SaveState::new("target/tmp/sv-unit-5", false);
        assert_eq!(
            state.confined_path("../outside.sd").unwrap_err().code,
            code::PATH_ESCAPE
        );
        assert_eq!(
            state.confined_path("C:\\abs.sd").unwrap_err().code,
            code::PATH_ESCAPE
        );
        assert_eq!(state.confined_path("").unwrap_err().code, code::ARG_MISSING);
    }

    /// 0.263 读档脚本传 **CWD 相对** `save/saveNNN.sd`(`es_saveload.yst`
    /// 实测,不带 `$_SAVE_PATH` 前缀):必须落到 save 根下 `saveNNN.sd`。
    /// 旧实现直接 `root.join(name)` 会变成 `<save>/save/saveNNN.sd`,
    /// LOAD 恒缺档、读档界面点击无反应。
    #[test]
    fn confined_path_maps_relative_save_prefix_into_root() {
        let root = temp_root("sv-unit-rel");
        std::fs::create_dir_all(&root).unwrap();
        let state = SaveState::new(&root, false);
        assert_eq!(
            state.confined_path("save/save001.sd").unwrap(),
            root.join("save001.sd")
        );
        assert_eq!(
            state.confined_path("save\\save001.sd").unwrap(),
            root.join("save001.sd")
        );
        // 重复分隔符按 Windows 语义折叠(脚本拼接多一个 `/` 不应判越界)。
        assert_eq!(
            state.confined_path("save//save001.sd").unwrap(),
            root.join("save001.sd")
        );
        // 裸文件名仍是 save 根下(系统存档 gsd.sd 的既有约定)。
        assert_eq!(state.confined_path("gsd.sd").unwrap(), root.join("gsd.sd"));
        // `save/../x` 仍拒绝。
        assert_eq!(
            state.confined_path("save/../x.sd").unwrap_err().code,
            code::PATH_ESCAPE
        );
        // 绝对/盘符/UNC 形式会在 `join` 时替换 save 根,必须拒绝
        // (目标不存在时 canonicalize 兜底不执行,写盘会落到根外)。
        for escape in ["C:/Windows/x.sd", "/etc/passwd", "//server/share/x.sd"] {
            assert_eq!(
                state.confined_path(escape).unwrap_err().code,
                code::PATH_ESCAPE,
                "绝对形式必须拒绝: {escape}"
            );
        }
    }

    /// `SAVE[DNO ID=图层]` → 容器 → `LOAD[ID]` 闭环:块必须是 btype 1,
    /// 载荷段长表 = `[1600][w*h*4]`,`LOAD[ID]` 读回同尺寸同像素。
    #[test]
    fn image_block_roundtrips_through_container() {
        let root = temp_root("sv-unit-image");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut state = SaveState::new(&root, true);
        state.set_container_version(0x1E0);
        let image = yu_rt::event::CapturedImage {
            width: 4,
            height: 3,
            rgba: (0..48).map(|i| (i * 5) as u8).collect(),
        };
        state.reserve_image(3, &image).expect("reserve");
        state.flush("thumb.sd").expect("flush");
        // 容器层:块类型 1 + 段长表自证。
        let bytes = std::fs::read(root.join("thumb.sd")).unwrap();
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"thumb.sd").unwrap();
        let entry = save.entry(3).expect("DNO3");
        assert_eq!(entry.btype, 1);
        let raw = entry.decompress(b"thumb.sd").unwrap();
        assert_eq!(&raw[0..4], &1600u32.to_le_bytes());
        assert_eq!(&raw[4..8], &(4u32 * 3 * 4).to_le_bytes());
        assert_eq!(raw.len(), 8 + 1600 + 48);
        // 读取端:同尺寸同像素。
        let back = state.load_image("thumb.sd", 3).expect("load_image");
        assert_eq!(back, image);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 官方 0.495 `save00001.sd` 的 DNO=3 必须解成 `100×75 RGBA`
    /// (真值层级 3;缺样本环境显式报错)。样本缩略图是黑屏,只钉形状。
    #[test]
    fn official_dno3_thumbnail_decodes_as_100x75() {
        let Some(sdk) = std::env::var_os("YURIS_SAMPLE_SDK0495") else {
            panic!("YURIS_SAMPLE_SDK0495 未设置(缺样本环境必须显式报错)");
        };
        // `YURIS_SAMPLE_SDK0495` 有两种既有约定(指向包根或 `システム/`),两种都接受。
        let sdk = PathBuf::from(&sdk);
        let path = ["data/save/save00001.sd", "システム/data/save/save00001.sd"]
            .iter()
            .map(|rel| sdk.join(rel))
            .find(|path| path.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "官方 save00001.sd 不可读(试过 {}/data/save 与 {}/システム/data/save)",
                    sdk.display(),
                    sdk.display()
                )
            });
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("官方 save00001.sd 不可读({e}): {}", path.display()));
        let root = temp_root("sv-official-thumb");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("save00001.sd"), &bytes).unwrap();
        let mut state = SaveState::new(&root, false);
        let image = state.load_image("save00001.sd", 3).expect("DNO3");
        assert_eq!((image.width, image.height), (100, 75));
        assert_eq!(image.rgba.len(), 30000);
        // 该样本是纯黑不透明(RGBA 0,0,0,255)。
        assert_eq!(&image.rgba[0..4], &[0, 0, 0, 255]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 单测专用根:本 crate `target/tmp` 下(系统 TEMP 在本环境不可写)。
    fn temp_root(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(name)
    }
    /// 官方 0.479(0x138)的缩略图块布局必须跟着容器版本走:
    /// A=1536、w/h 在 +0x70,且块类型 0 的 var_id 按官方写 0。
    /// 官方 0.479 LOAD 硬校验 `payload[0] == 0x600`(exe 0x440894)。
    #[test]
    fn image_block_uses_0479_layout_when_container_is_0138() {
        let root = temp_root("sv-unit-image-0479");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut state = SaveState::new(&root, true);
        state.set_container_version(0x0138);
        let image = yu_rt::event::CapturedImage {
            width: 137,
            height: 102,
            rgba: vec![0x11; 137 * 102 * 4],
        };
        state.reserve_image(3, &image).expect("reserve");
        state
            .reserve(
                1,
                VarRef::new(VarSpace::At, 2264),
                &int_snapshot(&[7], &[1]),
            )
            .expect("reserve int");
        state.flush("thumb0479.sd").expect("flush");
        let bytes = std::fs::read(root.join("thumb0479.sd")).unwrap();
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"thumb0479.sd").unwrap();
        let entry = save.entry(3).expect("DNO3");
        assert_eq!(entry.btype, 1);
        let raw = entry.decompress(b"thumb0479.sd").unwrap();
        assert_eq!(&raw[0..4], &1536u32.to_le_bytes());
        assert_eq!(&raw[4..8], &(137u32 * 102 * 4).to_le_bytes());
        let a = &raw[8..8 + 1536];
        assert_eq!(u32::from_le_bytes(a[0x70..0x74].try_into().unwrap()), 137);
        assert_eq!(u32::from_le_bytes(a[0x74..0x78].try_into().unwrap()), 102);
        assert_eq!(
            save.entry(1).expect("DNO1").var_id,
            0,
            "0.479 官方块类型 0 的 var_id 写 0"
        );
        let back = state.load_image("thumb0479.sd", 3).expect("load_image");
        assert_eq!(back, image);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 未取证版本的图像块不猜布局:跳过缩略图并挂号,变量块仍写盘。
    #[test]
    fn image_block_is_skipped_for_unknown_container_version() {
        let root = temp_root("sv-unit-image-unknown");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut state = SaveState::new(&root, true);
        state.set_container_version(0x0555);
        let image = yu_rt::event::CapturedImage {
            width: 2,
            height: 2,
            rgba: vec![0x22; 16],
        };
        state.reserve_image(3, &image).expect("reserve");
        state
            .reserve(
                1,
                VarRef::new(VarSpace::At, 2264),
                &int_snapshot(&[7], &[1]),
            )
            .expect("reserve int");
        state.flush("thumb-unknown.sd").expect("flush");
        let bytes = std::fs::read(root.join("thumb-unknown.sd")).unwrap();
        let save = yu_format::yssd::YssdSave::parse(&bytes, b"thumb-unknown.sd").unwrap();
        assert!(save.entry(1).is_some(), "变量块必须照常落盘");
        assert!(save.entry(3).is_none(), "未知布局的图像块必须跳过");
        assert!(
            state
                .take_diags()
                .iter()
                .any(|d| d.code == code::IMAGE_LAYOUT),
            "跳过图像块必须挂号 sv.image.layout"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 官方 0.479(0x138)`save00001.sd` 的 DNO=3 必须解成真实尺寸。
    /// 样本来源:`YURIS_SAMPLE_SAVE0479` = 含 `save00001.sd` 的 `save/` 目录
    /// (本机实测 `<0.479 商业样本 A>` 与 `<0.474 旧运行时样本>` 均为 137×102 / 152×114)。缺样本显式
    /// skip 并打印,不空跑通过。
    #[test]
    fn official_0479_thumbnail_honours_descriptor_wh_offset() {
        let Some(dir) = std::env::var_os("YURIS_SAMPLE_SAVE0479") else {
            println!("SKIP[yssd] 未设置 YURIS_SAMPLE_SAVE0479(0.479 官方存档样本目录)");
            return;
        };
        let path = PathBuf::from(dir).join("save00001.sd");
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("0.479 官方 save00001.sd 不可读({e}): {}", path.display()));
        let root = temp_root("sv-official-thumb-0479");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("save00001.sd"), &bytes).unwrap();
        let mut state = SaveState::new(&root, false);
        let image = state.load_image("save00001.sd", 3).expect("DNO3");
        // A=1536 的官方描述符 w/h 在 +0x70;旧读端按 +0x68/+0x78 找会失败。
        assert!(image.width > 0 && image.height > 0);
        assert_eq!(image.rgba.len(), (image.width * image.height * 4) as usize);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// 含中文的工程根:脚本拿到的 `$_SAVE_PATH` 是 CP932 投影(`?`),
/// save 层必须按同一投影匹配并映射回真实根,不能因 `?` 拒绝合法路径。
///
/// 回归点:`<v555-2>` 根目录每次启动 4 条
/// `sv.path.escape`(`save30001/2.sd`),中文被写成 `?`。
#[test]
fn confined_path_accepts_cp932_projected_root() {
    let abs = std::env::current_dir()
        .expect("cwd")
        // 目录名故意含 CP932 不可表示的汉字,才走“投影 ≠ 真实根”分支;
        // 用 `v555-2-cp932` 之类纯 ASCII 名会让本用例失去意义。
        .join("target/tmp/v555-2-测试/save");
    let state = SaveState::new(abs.clone(), false);
    let visible = script_visible_root(&abs);
    assert_ne!(visible, abs, "测试前置:根里的中文必须在 CP932 下不可表示");
    let child = visible.join("save30001.sd");
    let got = state
        .confined_path(&child.to_string_lossy())
        .expect("脚本可见投影前缀应放行");
    assert_eq!(got, abs.join("save30001.sd"), "必须映射回真实根做 I/O");
    // 祖先仍然拒绝:投影不能成为绕过前缀校验的后门。
    let parent = visible.parent().expect("投影根有父目录");
    assert!(
        state.confined_path(&parent.to_string_lossy()).is_err(),
        "投影根的父目录必须拒绝"
    );
}

/// 路径越界防护:save 根的**祖先**绝不能被当作合法绝对路径。
///
/// 回归点:`FILEACT[CREATE=1 FOLDER=$es.SAVEPATH]` 需要放行 save 根本身
/// (及下层),但词法兜底若写成 `root.starts_with(raw)` 就会连
/// `D:/.../project-eris`(save 的父目录)一起放行 —— 脚本可以借此
/// 在上层目录读删文件。
#[test]
fn confined_path_rejects_save_root_ancestor() {    // 生产路径的 save 根一定是**绝对**路径(宿主注入 `$_SAVE_PATH`);
    // 这里必须同构构造,否则 `is_absolute()` 为 false 会走相对分支。
    let abs = std::env::current_dir()
        .expect("cwd")
        .join("target/tmp/sv-confine-a/b/save");
    let state = SaveState::new(abs.clone(), false);
    let root = state.root.clone();
    assert!(root.is_absolute(), "测试前置:save 根须为绝对路径");
    let parent = root.parent().expect("save 根有父目录").to_path_buf();

    // save 根本身:放行(CREATE 场景)。
    state
        .confined_path(&root.to_string_lossy())
        .expect("save 根本身应放行");

    // 其下层绝对路径:放行。
    let child = root.join("save30001.sd");
    state
        .confined_path(&child.to_string_lossy())
        .expect("save 根下层应放行");

    // 祖先目录:必须拒绝。
    let err = state
        .confined_path(&parent.to_string_lossy())
        .expect_err("save 根的祖先必须被拒绝");
    assert_eq!(err.code, code::PATH_ESCAPE, "祖先应报 PATH_ESCAPE");
    }

/// v555 `SAVE[MEM=99999]` 打包(`0x44d7a8`):12 字节头
/// `0,1,0u16,packed,unpacked` + 500 条 `raw_len|comp_len|zlib(level1)`;
/// 空槽写 `0/0` 且不写数据。
#[test]
fn mem_99999_pack_matches_official_layout() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-unit");
    let _ = std::fs::remove_dir_all(&root);
    let mut state = SaveState::new(&root, false);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    let snap = |vals: &[i64], dims: &[u32]| VarSnapshot {
        ty: ElemType::Int,
        dims: dims.to_vec(),
        data: vals.iter().map(|&v| Value::Int(v)).collect(),
    };

    state
        .reserve(7, VarRef::new(VarSpace::At, 0x0a43), &snap(&[11], &[]))
        .expect("reserve slot0");
    state.save_mem(0).expect("save slot0");
    state
        .reserve(7, VarRef::new(VarSpace::At, 0x0a43), &snap(&[33, 44], &[2]))
        .expect("reserve slot499");
    state.save_mem(499).expect("save slot499");

    state.pack_mem().expect("pack");
    let packed = state.packed_mem().expect("packed buffer");
    assert_eq!(&packed[0..4], &[0, 1, 0, 0], "header magic/version");
    let packed_total = u32::from_le_bytes(packed[4..8].try_into().unwrap());
    let unpacked_total = u32::from_le_bytes(packed[8..12].try_into().unwrap());
    assert_eq!(
        usize::try_from(packed_total).unwrap(),
        packed.len() - 12,
        "packed_total = 条目区实际长度"
    );

    let mut cursor = 12usize;
    let mut sum_packed = 0u64;
    let mut sum_unpacked = 0u64;
    for slot in 0..500u32 {
        let raw_len = u32::from_le_bytes(packed[cursor..cursor + 4].try_into().unwrap());
        cursor += 4;
        let comp_len = u32::from_le_bytes(packed[cursor..cursor + 4].try_into().unwrap());
        cursor += 4;
        sum_unpacked += 8 + u64::from(raw_len);
        sum_packed += 8 + u64::from(comp_len);
        if raw_len == 0 {
            assert_eq!(comp_len, 0, "空槽 {slot} 的压缩长必须为 0");
            continue;
        }
        let comp = &packed[cursor..cursor + usize::try_from(comp_len).unwrap()];
        cursor += comp.len();
        let raw = yu_format::yssd::zlib_decompress(comp, raw_len, b"mem-pack", slot)
            .expect("zlib payload");
        assert_eq!(
            &raw,
            state.mem_slot(slot).expect("saved slot"),
            "槽 {slot} 解包后应等于 SAVE[MEM] 容器"
        );
    }
    assert_eq!(cursor, packed.len(), "条目区必须恰好耗尽");
    assert_eq!(u64::from(packed_total), sum_packed);
    assert_eq!(u64::from(unpacked_total), sum_unpacked);
    assert!(packed_total < unpacked_total, "zlib 压缩应小于原始长度");
}

/// `SAVE[MEM=n DNO=0]`:内存槽 DNO 0 基(VM 已放宽),宿主不得再按 1 基拒绝。
#[test]
fn mem_save_accepts_dno_zero() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-dno0");
    let mut state = SaveState::new(&root, false);
    let snap = VarSnapshot {
        ty: ElemType::Int,
        dims: Vec::new(),
        data: vec![Value::Int(7)],
    };
    state
        .reserve(0, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect("MEM 的 DNO=0 必须被接受");
}

/// v555 的 DNO=1024 **不是**保留号;只有同一写盘窗口的重复预约才报错。
///
/// 证据:v555 `SAVE 0x44b874:155` 对 `DAT_0086a13c[DNO] != 0` 统一报错,
/// 处理体全程没有 `0x400` 特例;普通 1024 与其它 DNO 同路。0.495 保持
/// 既有「同 DNO 替换」(`0x44c740`)。
#[test]
fn dno_1024_is_ordinary_and_v555_rejects_duplicate_reservation() {
    let root = std::path::PathBuf::from("target/tmp/sv-dno1024-ordinary");
    let snap = VarSnapshot {
        ty: ElemType::Int,
        dims: Vec::new(),
        data: vec![Value::Int(7)],
    };
    let mut v555 = SaveState::new(&root, false);
    v555.set_duplicate_dno_error(true);
    v555.reserve(1024, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect("v555 普通 DNO=1024 必须被接受(无 0x400 特例)");
    let err = v555
        .reserve(1024, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect_err("v555 同窗口重复预约必须报错");
    assert_eq!(err.code, code::ARG_RANGE);

    let mut legacy = SaveState::new(&root, false);
    legacy
        .reserve(1024, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect("旧版 1024 是普通块");
    legacy
        .reserve(1024, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect("旧版同 DNO 仍是替换语义");
}

/// 官方 `SAVE[FILE]` 是更新已有容器:未预约的旧块必须保留。
///
/// 证据:`es_textkidoku.yst` 的 INFO.SAVE 只预约 1001..1004,官方
/// `kidoku.sd` 仍有 DNO=4;从零重建会让官方 477 行 `LOAD[DNO]` 报缺块。
#[test]
fn file_flush_preserves_existing_blocks_not_reserved() {
    let root = std::path::PathBuf::from("target/tmp/sv-preserve-blocks");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("save")).expect("create save dir");
    let old_dno4 = yu_format::yssd::encode_block_body(0, 1, 0x0a44, b"old-line");
    let old_dno1001 = yu_format::yssd::encode_block_body(0, 1, 0x0a45, b"old-info");
    let mut writer = yu_format::yssd::YssdWriter::new(0x1E0);
    writer.set_block(4, old_dno4.clone());
    writer.set_block(1001, old_dno1001);
    std::fs::write(root.join("save/kidoku.sd"), writer.build()).expect("seed");

    let snap = VarSnapshot {
        ty: ElemType::Int,
        dims: Vec::new(),
        data: vec![Value::Int(7)],
    };
    let mut state = SaveState::new(root.join("save"), true);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    state
        .reserve(1001, VarRef::new(VarSpace::At, 0x0a45), &snap)
        .unwrap();
    state.flush("kidoku.sd").expect("flush");

    let bytes = std::fs::read(root.join("save/kidoku.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"kidoku.sd").expect("parse");
    assert_eq!(
        save.entry(4).expect("DNO4 preserved").compressed,
        old_dno4[12..],
        "未预约的 DNO=4 必须逐字节保留"
    );
    assert_eq!(save.entry(1001).expect("DNO1001").var_id, 0x0a45);
    assert_ne!(
        save.entry(1001).expect("DNO1001").compressed,
        yu_format::yssd::encode_block_body(0, 1, 0x0a45, b"old-info")[12..],
        "预约块必须被新快照覆盖"
    );
}

/// `SAVE[MEM=99999]` 之后的下一次 `SAVE[FILE]` 把完整 500 槽包写成
/// DNO=1024;系统存档不调用 MEM=99999,因此不带该块。
#[test]
fn mem_99999_pack_is_written_to_next_file_save_only() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-file");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let snap = VarSnapshot {
        ty: ElemType::Int,
        dims: Vec::new(),
        data: vec![Value::Int(7)],
    };
    let mut state = SaveState::new(&root, true);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    state
        .reserve(1, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .unwrap();
    state.save_mem(0).expect("save mem");
    state.pack_mem().expect("pack");
    let packed = state.packed_mem().expect("packed").to_vec();

    state.flush("save50001.sd").expect("player flush");
    let bytes = std::fs::read(root.join("save50001.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"save50001").expect("parse");
    let entry = save.entry(1024).expect("DNO=1024");
    assert_eq!((entry.btype, entry.strict, entry.var_id), (0, 1, 0));
    assert_eq!(entry.compressed, packed[12..], "载荷 = 块体去掉 12 字节头");
    assert_eq!(
        entry.compressed.len() as u32,
        u32::from_le_bytes(packed[4..8].try_into().unwrap()),
        "块头 clen = 包内 packed_total"
    );
    assert_eq!(
        entry.ulen,
        u32::from_le_bytes(packed[8..12].try_into().unwrap()),
        "块头 ulen = 包内 unpacked_total"
    );

    // 待写标记已消费:随后的系统存档不得带 DNO=1024。
    state.flush("config.sd").expect("system flush");
    let bytes = std::fs::read(root.join("config.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"config.sd").expect("parse");
    assert!(save.entry(1024).is_none(), "系统存档不得带内存包");
    // `SAVE[MEM]` 与 `SAVE[FILE]` 一样在返回前释放块缓冲;config.sd
    // 不能继承 save_mem 之前的 DNO=1 快照(跨文件泄漏)。
    assert_eq!(save.entries.len(), 0, "系统存档不得继承内存存档的块");
}

/// 包后普通 `SAVE[DNO=1024]`:官方包已写进块缓冲(重复表非零),
/// 后到者按 `0x44b874:155` 错误返回 -1。
#[test]
fn mem_pack_stages_dno_1024_and_rejects_later_reservation() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-dup");
    let snap = VarSnapshot {
        ty: ElemType::Int,
        dims: Vec::new(),
        data: vec![Value::Int(7)],
    };
    let mut state = SaveState::new(&root, false);
    state.set_duplicate_dno_error(true);
    state.pack_mem().expect("pack");
    let err = state
        .reserve(1024, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect_err("包已暂存 1024,普通 1024 必须报重复");
    assert_eq!(err.code, code::ARG_RANGE);
}

/// 普通 1024 先预约、包后到:官方 `FUN_0044d82c` 直接覆盖块缓冲,
/// 包赢且不报重复;内核保留普通预约后由包最后覆盖,并留 verbose 痕迹。
#[test]
fn mem_pack_after_ordinary_1024_overwrites_pack_block() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-overwrite");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let snap = VarSnapshot {
        ty: ElemType::Int,
        dims: Vec::new(),
        data: vec![Value::Int(7)],
    };
    let mut state = SaveState::new(&root, true);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    state.set_duplicate_dno_error(true);
    state
        .reserve(1024, VarRef::new(VarSpace::At, 0x0a43), &snap)
        .expect("ordinary 1024 first");
    state.pack_mem().expect("pack after");
    let packed = state.packed_mem().expect("packed").to_vec();
    state.flush("save00002.sd").expect("flush");
    let bytes = std::fs::read(root.join("save00002.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"save00002").expect("parse");
    let entry = save.entry(1024).expect("DNO=1024");
    assert_eq!(
        entry.compressed,
        packed[12..],
        "包后到必须覆盖普通 1024 块,不是普通快照"
    );
    let diags = state.take_diags();
    assert!(
        diags
            .iter()
            .any(|d| d.detail.contains("内存包覆盖同窗口预约的 DNO=1024")),
        "覆盖必须有痕迹(官方静默): {:?}",
        diags
    );
}

/// `SAVE[MEM=n]` 序列化当前块缓冲(含包),成功后包不再等下一次文件存档。
#[test]
fn mem_save_consumes_staged_pack() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-memsave");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let mut state = SaveState::new(&root, true);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    state.pack_mem().expect("pack");
    state.save_mem(5).expect("SAVE[MEM=5] consumes the staged buffer");
    let mem_bytes = state.mem_slot(5).expect("memory slot");
    let mem_save = yu_format::yssd::YssdSave::parse(mem_bytes, b"mem5").expect("parse mem slot");
    assert!(
        mem_save.entry(1024).is_some(),
        "内存槽容器应带当前块缓冲里的 DNO=1024 包"
    );
    state.flush("save00003.sd").expect("flush");
    let bytes = std::fs::read(root.join("save00003.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"save00003").expect("parse");
    assert!(
        save.entry(1024).is_none(),
        "MEM 存档已清空块缓冲,后续文件存档不得再带包"
    );
}

/// `SAVEEND` 丢弃未冲刷的包:官方 `0x44dc1c` 调 `FUN_00469ac0(-1)`,
/// 连块缓冲一起释放,后续 `SAVE[FILE]` 不得再带 DNO=1024。
#[test]
fn save_end_discards_unflushed_pack() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-saveend");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let mut state = SaveState::new(&root, true);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    state.pack_mem().expect("pack");
    state.save_end();
    state.flush("save00004.sd").expect("flush after SAVEEND");
    let bytes = std::fs::read(root.join("save00004.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"save00004").expect("parse");
    assert!(
        save.entry(1024).is_none(),
        "SAVEEND 已释放块缓冲,包不得留到下一次文件存档"
    );
}

/// 空内存包:官方全空存档(`<v500-relirium>`/`<v555-pieces>`)的 DNO=1024 是
/// `clen=ulen=4000` 的全零载荷;500 个空槽各占 8 字节。
#[test]
fn empty_mem_pack_is_4000_zero_bytes() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-empty");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let mut state = SaveState::new(&root, true);
    state.set_container_version(0x1E0);
    state.set_block_codec(yu_format::yssd::BlockCodec::Zlib);
    state.pack_mem().expect("pack");
    assert!(
        state.packed_mem().expect("packed")[12..]
            .iter()
            .all(|&b| b == 0),
        "空包条目区必须是 500*8 个零字节"
    );
    state.flush("save50001.sd").expect("flush");
    let bytes = std::fs::read(root.join("save50001.sd")).expect("read");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"save50001").expect("parse");
    let entry = save.entry(1024).expect("DNO=1024");
    assert_eq!(entry.ulen, 4000);
    assert_eq!(entry.compressed.len(), 4000);
    assert!(entry.compressed.iter().all(|&b| b == 0));
}

/// v555 `LOAD[FILE DNO=1024]`:块载荷 = 500×(`raw_len|comp_len|zlib`),
/// 不含第二份 12 字节头;读回 `mem_slots`,空槽不建槽。
#[test]
fn load_mem_pack_reads_official_500_slot_layout() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-pack-load");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create root");
    let raw0 = b"slot0-container".to_vec();
    let raw499 = b"slot499-container".to_vec();
    let mut body = Vec::new();
    let mut packed_total = 0u32;
    let mut unpacked_total = 0u32;
    for slot in 0..500u32 {
        let raw = match slot {
            0 => Some(raw0.as_slice()),
            499 => Some(raw499.as_slice()),
            _ => None,
        };
        let (raw_len, comp) = match raw {
            Some(raw) => (
                u32::try_from(raw.len()).unwrap(),
                yu_format::yssd::zlib_compress_level1(raw),
            ),
            None => (0, Vec::new()),
        };
        let comp_len = u32::try_from(comp.len()).unwrap();
        packed_total += 8 + comp_len;
        unpacked_total += 8 + raw_len;
        body.extend_from_slice(&raw_len.to_le_bytes());
        body.extend_from_slice(&comp_len.to_le_bytes());
        body.extend_from_slice(&comp);
    }
    let mut packed = vec![0u8, 1, 0, 0];
    packed.extend_from_slice(&packed_total.to_le_bytes());
    packed.extend_from_slice(&unpacked_total.to_le_bytes());
    packed.extend_from_slice(&body);

    // `packed` 本身就是**块体**:12 字节块头(0/1/0/clen/ulen)+ 500 条
    // 槽记录;载荷里不再放第二份 12 字节头。
    let mut writer = yu_format::yssd::YssdWriter::new(0x1E0);
    writer.set_block(1024, packed);
    std::fs::write(root.join("save70000.sd"), writer.build()).expect("write pack");

    let mut state = SaveState::new(&root, false);
    state.mem_slots.insert(90_001, b"high-slot".to_vec());
    state.load_mem_pack("save70000.sd").expect("load pack");
    assert_eq!(state.mem_slot(0), Some(raw0.as_slice()));
    assert_eq!(state.mem_slot(499), Some(raw499.as_slice()));
    assert_eq!(state.mem_slot(1), None, "空槽不得建槽");
    assert_eq!(
        state.mem_slot(90_001),
        Some(b"high-slot".as_slice()),
        "包只覆盖 0..499,高号稀疏槽保留"
    );
    assert_eq!(state.mem_slots_len(), 3);
}

/// 用官方玩家存档验证 500 槽读取(样本路径由环境变量显式给出,缺省跳过)。
#[test]
#[ignore = "设置 YURIS_OFFICIAL_SAVE=<官方玩家 .sd> 后手动运行"]
fn official_player_save_pack_loads() {
    let Ok(path) = std::env::var("YURIS_OFFICIAL_SAVE") else {
        eprintln!("skip: YURIS_OFFICIAL_SAVE 未设置");
        return;
    };
    let path = std::path::PathBuf::from(path);
    let root = path.parent().expect("官方存档父目录").to_path_buf();
    let file = path
        .file_name()
        .expect("官方存档文件名")
        .to_string_lossy()
        .into_owned();
    let bytes = std::fs::read(&path).expect("read official save");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"official").expect("parse");
    let official = save.entry(1024).expect("DNO=1024").compressed.clone();
    let mut state = SaveState::new(root, false);
    state.load_mem_pack(&file).expect("官方 500 槽包");
    let used: Vec<u32> = state
        .mem_slots
        .keys()
        .copied()
        .filter(|slot| *slot < 500)
        .collect();
    assert!(!used.is_empty(), "官方玩家存档应有非空内存槽");
    for slot in used {
        let raw = state.mem_slot(slot).expect("slot");
        assert_eq!(&raw[..4], b"YSSD", "槽 {slot} 应是完整 YSSD 容器");
    }
    // 读回后再 pack,载荷必须与官方 DNO=1024 逐字节一致。
    state.pack_mem().expect("repack");
    let packed = state.packed_mem().expect("packed");
    assert_eq!(
        &packed[12..],
        official.as_slice(),
        "重打包载荷应与官方逐字节一致"
    );
    assert_eq!(&packed[..4], &[0, 1, 0, 0]);
    assert_eq!(
        u32::from_le_bytes(packed[4..8].try_into().unwrap()),
        official.len() as u32,
        "packed_total"
    );
}

/// 官方 `SAVE[FILE]` 的更新语义(真值层级 3):把官方存档原样交给
/// `flush`(无预约、无内存包),所有旧块必须逐字节保留。
///
/// 需 `YURIS_OFFICIAL_SAVE=<官方 .sd>` 手动运行:
/// `YURIS_OFFICIAL_SAVE=... cargo test -p yu-save -- --ignored official_save_flush_preserves_all_blocks`
#[test]
#[ignore = "设置 YURIS_OFFICIAL_SAVE=<官方玩家 .sd> 后手动运行"]
fn official_save_flush_preserves_all_blocks() {
    let Ok(path) = std::env::var("YURIS_OFFICIAL_SAVE") else {
        eprintln!("skip: YURIS_OFFICIAL_SAVE 未设置");
        return;
    };
    let path = std::path::PathBuf::from(path);
    let file = path
        .file_name()
        .expect("官方存档文件名")
        .to_string_lossy()
        .into_owned();
    let bytes = std::fs::read(&path).expect("read official save");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"official").expect("parse");
    let tmp = std::path::PathBuf::from("target/tmp/sv-official-preserve");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create tmp");
    std::fs::write(tmp.join(&file), &bytes).expect("seed");
    let mut state = SaveState::new(&tmp, true);
    state.flush(&file).expect("flush");
    let rewritten = std::fs::read(tmp.join(&file)).expect("read rewritten");
    let rewritten =
        yu_format::yssd::YssdSave::parse(&rewritten, b"rewritten").expect("parse rewritten");
    assert_eq!(
        rewritten.entries.len(),
        save.entries.len(),
        "块数必须不变"
    );
    for entry in &save.entries {
        let got = rewritten
            .entry(entry.dno)
            .unwrap_or_else(|| panic!("DNO={} 丢失", entry.dno));
        assert_eq!(
            (got.btype, got.strict, got.var_id),
            (entry.btype, entry.strict, entry.var_id),
            "DNO={} 块头必须保留",
            entry.dno
        );
        assert_eq!(
            got.compressed, entry.compressed,
            "DNO={} 载荷必须逐字节保留",
            entry.dno
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// v555 缩略图块 zlib level9 逐字节(真值层级 3):官方 `0x1E0` 存档
/// DNO=3 解出的 raw 按 level9 重压,压缩流必须与原块一致。
/// 0.495/0.481 的缩略图不是 1680 描述符,显式跳过。
#[test]
#[ignore = "设置 YURIS_OFFICIAL_SAVE=<官方 v555 玩家 .sd> 后手动运行"]
fn official_v555_thumbnail_recompresses_byte_exact() {
    let Ok(path) = std::env::var("YURIS_OFFICIAL_SAVE") else {
        eprintln!("skip: YURIS_OFFICIAL_SAVE 未设置");
        return;
    };
    let bytes = std::fs::read(&path).expect("read official save");
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"official").expect("parse");
    let Some(entry) = save.entry(3) else {
        eprintln!("skip: 官方存档没有 DNO=3 缩略图");
        return;
    };
    let raw = entry.decompress(b"official").expect("decompress DNO=3");
    let a_len = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
    if a_len != crate::image_block::LAYOUT_V555.descriptor_len {
        eprintln!("skip: DNO=3 描述符 A={a_len},不是 v555 布局");
        return;
    }
    let body = yu_format::yssd::encode_block_body_zlib9(
        entry.btype,
        entry.strict,
        entry.var_id,
        &raw,
    );
    assert_eq!(
        &body[12..],
        entry.compressed.as_slice(),
        "DNO=3 压缩流必须与官方逐字节一致"
    );
}

/// v555 `SAVE[MEM=n]` / `LOAD[MEM=n]`:内存槽与文件存档共用同一 YSSD
/// 容器;不落盘,槽号稀疏(实测 90000+),`SAVEEND` 不清内存槽。
#[test]
fn mem_save_roundtrips_container_without_disk() {
    let root = std::path::PathBuf::from("target/tmp/sv-mem-unit");
    let _ = std::fs::remove_dir_all(&root);
    let mut state = SaveState::new(&root, false);
    state.set_container_version(0x1E0);
    state
        .reserve(
            7,
            VarRef::new(VarSpace::At, 0x0a43),
            &VarSnapshot {
                ty: ElemType::Int,
                dims: vec![2],
                data: vec![Value::Int(11), Value::Int(22)],
            },
        )
        .expect("reserve");
    // <v555-pc> 实测槽号含 90000+;稀疏表必须原样接受。
    state.save_mem(90_001).expect("save mem");
    assert_eq!(state.mem_slots_len(), 1);
    assert!(!root.exists() || std::fs::read_dir(&root).unwrap().next().is_none());

    let bytes = state.mem_slot(90_001).expect("slot").to_vec();
    let save = yu_format::yssd::YssdSave::parse(&bytes, b"mem[90001]").expect("parse");
    assert_eq!(save.version, 0x1E0);
    assert_eq!(save.entries.len(), 1);
    assert_eq!(save.entry(7).expect("dno7").var_id, 0x0a43);

    let block = state.load_block_mem(90_001, 7).expect("load mem");
    assert_eq!(block.vars.len(), 1);
    assert_eq!(
        block.vars[0].snap.data,
        vec![Value::Int(11), Value::Int(22)]
    );
    // 未写过的槽是显式错误,不退化成空块。
    let err = state.load_block_mem(90_002, 7).expect_err("missing");
    assert_eq!(err.code, code::MEM_MISSING);

    // SAVEEND 只清预约表,内存槽保留(官方 0x44e1a0 同义)。
    state.save_end();
    assert_eq!(state.reservations_len(), 0);
    assert_eq!(state.mem_slots_len(), 1);
}
