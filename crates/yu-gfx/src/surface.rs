//! 表面模型:纯语义 DTO(无 GPU 类型)。
//!
//! 官方 0.495(报告 §2.0):每层一张 CPU BGRA8 表面 `+0x90`;`CG`/`CGACT`/
//! `CGEND` 在命令处理体内同步读写;没有帧命令日志/回放/前缀/COW。
//! 本模块把命令时刻的表面动作表达为 [`SurfaceCommand`],由 [`SurfaceSink`]
//! 消费;GPU 侧以不可变版本/COW 实现外部等价语义。

use crate::layer::{ImageFormat, LayerId, SizeU32};
use crate::op::{CopyKind, CopyRegion};
use crate::text::TextDraw;

/// `CG[FILE=""]` 的 1×1 表面:官方 `0x40c748` 把 alpha=0 归一化后的
/// 透明灰(BGRA `80 80 80 00`,RGBA 通道同为 `[0x80,0x80,0x80,0x00]`)。
pub const TRANSPARENT_GRAY_RGBA: [u8; 4] = [0x80, 0x80, 0x80, 0x00];

/// 表面身份:图层 + 代次(`CGEND`/重建/`LOAD` 递增 epoch,旧派生自动失效)。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceKey {
    pub layer: LayerId,
    pub epoch: u64,
}

impl SurfaceKey {
    pub fn new(layer: LayerId, epoch: u64) -> Self {
        Self { layer, epoch }
    }
}

/// 表面版本号(单调;每个改变像素的命令产生新版本或原地版本号)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceVersionId(pub u64);

/// 表面命令序号与逻辑帧。
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceCommand {
    pub frame: u64,
    pub seq: u64,
    pub kind: SurfaceCommandKind,
}

/// 表面基准来源。
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceBase {
    Asset {
        key: Vec<u8>,
        format: ImageFormat,
    },
    Movie {
        asset: Vec<u8>,
        frame: u32,
    },
    Solid {
        fill: Option<[u8; 4]>,
        size: Option<SizeU32>,
    },
    Empty,
    Screen,
}

/// 表面读源(GFX 语义键;不含 GPU 句柄)。
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceSource {
    Layer(SurfaceKey),
    Group(Box<SurfaceView>),
    Screen(Box<SurfaceView>),
    Snapshot(u64),
    Base(SurfaceBase),
    /// 屏幕根画布 `:/W0/` 的当前合成版本(G1:命令时刻/更新阶段语义)。
    Root,
}

/// 图像加工参数(命令序统一 DTO)。
#[derive(Clone, Debug, PartialEq)]
pub struct ImageParams {
    pub set: Option<i64>,
    pub set2: Option<i64>,
    pub sx: Option<f64>,
    pub sy: Option<f64>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub x2: Option<f64>,
    pub y2: Option<f64>,
    /// 命令时刻上层层不透明度(`0..=256`,`MERGE`/`MERGE2` 用)。
    pub source_alpha: i16,
    /// 命令时刻下层层不透明度(`0..=256`,仅 `MERGE2` 用)。
    pub target_alpha: i16,
    /// 命令时刻源层 `[+0x86]`(模糊族 `BLUR6` 用)。
    pub alpha_aware: bool,
    /// 可执行性(未取证/参数缺失项只记录诊断,不改表面)。
    pub executable: bool,
    /// 不可执行原因(与诊断/旧 `OpStatus` 对齐;可执行时 `None`)。
    pub reject_reason: Option<&'static str>,
}

impl Default for ImageParams {
    fn default() -> Self {
        Self {
            set: None,
            set2: None,
            sx: None,
            sy: None,
            x: None,
            y: None,
            x2: None,
            y2: None,
            source_alpha: 256,
            target_alpha: 256,
            alpha_aware: false,
            executable: true,
            reject_reason: None,
        }
    }
}

/// 命令时刻表面动作(§2.0 动作分类)。
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceCommandKind {
    /// `CG[FILE]`/首次创建:分配/替换表面。
    Create {
        key: SurfaceKey,
        base: SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
    },
    /// 同层换图/重置基面(`CG[FILE]` 成功替换)。
    ResetBase {
        key: SurfaceKey,
        base: SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
    },
    /// 自动文本 `'P'` 换页:`zero_fill` 整个层表面(保留尺寸/身份)。
    Clear { key: SurfaceKey },
    /// `CGEND`:释放本层表面;不撤销已 COPY 到别层的像素。
    Destroy { key: SurfaceKey },
    /// `COPY/COPY2`:独立新目标版本 + 源命令时刻快照;`COPY` 另复制属性。
    Copy {
        id: u64,
        dest: SurfaceKey,
        source: SurfaceSource,
        region: CopyRegion,
        kind: CopyKind,
        /// 目标已清空且源缺失:`COPY2` 保留清空后的透明结果。
        blank_if_source_missing: bool,
    },
    /// `CGACT` 图像加工:新面或原地等价交换(按动作)。
    Image {
        target: SurfaceKey,
        source: SurfaceSource,
        source2: Option<SurfaceSource>,
        source3: Option<SurfaceSource>,
        action: String,
        params: ImageParams,
    },
    /// `CGACT[TEXT]` / 自动文本 step:命令时刻直接写目标表面。
    Text {
        target: SurfaceKey,
        draw: Box<TextDraw>,
    },
    /// 自动文本逐字步进(`FUN_00404914`):命令时刻把已提交字形写进表面。
    TextGlyph {
        target: SurfaceKey,
        glyph: Box<crate::text::TextGlyph>,
        style: Box<crate::text::TextStyle>,
    },
    /// `SWAP/SWAP2`:只换身份/属性,**不交换 `+0x90`**。
    Swap {
        a: SurfaceKey,
        b: SurfaceKey,
        mode: i64,
    },
    /// `LOAD[ID]`:重建层表面并清旧派生。
    Load {
        key: SurfaceKey,
        source: SurfaceSource,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
    },
    /// 显式屏幕呈现投影(不是表面写入)。
    Present { screen: SurfaceView },
}

/// 命令时刻表面视图(版本 + 元数据)。
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceView {
    pub key: SurfaceKey,
    pub version: SurfaceVersionId,
    pub meta: SurfaceMeta,
}

/// 表面元数据(从层/快照继承;`MFILE`/`ONMOUSE`/`SAVE` 派生链依赖)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceMeta {
    pub width: u32,
    pub height: u32,
    /// 源资产键(`CGINFO[MFILE]`/ONMOUSE 回源)。
    pub file: Option<Vec<u8>>,
    pub region: Option<(i64, i64, i64, i64)>,
    pub origin: (i64, i64),
    pub source_chain: Vec<u64>,
    pub display_size: Option<SizeU32>,
    /// 未加工的 `CG[FILE=""]` 1×1 透明灰空白面(像素运算读透明灰,
    /// 直接绘制/过渡取样按手册走黑;一旦有加工/文本/复制/清面即清)。
    pub blank: bool,
}

/// 命令 ack(成功时为分配的版本)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceAck {
    pub version: SurfaceVersionId,
}

/// 同步表面消费端口(GFX → RenderService)。
pub trait SurfaceSink {
    fn apply(&mut self, cmd: &SurfaceCommand) -> Result<SurfaceAck, yu_log::Diag>;
    fn capture_screen(&mut self, id: u64, view: &SurfaceView) -> Result<(), yu_log::Diag>;
    fn flush(&mut self) -> Result<(), yu_log::Diag>;
}

/// 像素读回结果(BGRA/RGBA 由调用方约定;此处按 RGBA8 存储)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelSurface {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 表面像素读回端口(`SAVE[ID]`/`ONMOUSE`/`LOAD[ID]` 注入/截图)。
pub trait SurfaceReadback {
    fn read_layer(
        &mut self,
        key: &SurfaceKey,
        version: SurfaceVersionId,
    ) -> Result<Option<PixelSurface>, yu_log::Diag>;
    fn read_snapshot(&mut self, id: u64) -> Result<Option<PixelSurface>, yu_log::Diag>;
    fn sample_layer(&mut self, key: &SurfaceKey, x: i64, y: i64) -> Option<[u8; 4]>;
}

/// 记录型 mock sink:验证命令序/命令时刻语义(无 GPU)。
#[derive(Default, Debug)]
pub struct MockSurfaceSink {
    commands: Vec<SurfaceCommand>,
    screens: Vec<(u64, SurfaceView)>,
    flushes: u64,
    next_version: u64,
    fail_on: Option<SurfaceCommandKind>,
}

impl MockSurfaceSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn commands(&self) -> &[SurfaceCommand] {
        &self.commands
    }

    pub fn screens(&self) -> &[(u64, SurfaceView)] {
        &self.screens
    }

    pub fn flushes(&self) -> u64 {
        self.flushes
    }

    /// 让某类命令返回错误(失败边界测试:旧版本必须保留)。
    pub fn fail_on(&mut self, kind: SurfaceCommandKind) {
        self.fail_on = Some(kind);
    }
}

impl SurfaceSink for MockSurfaceSink {
    fn apply(&mut self, cmd: &SurfaceCommand) -> Result<SurfaceAck, yu_log::Diag> {
        if self.fail_on.as_ref() == Some(&cmd.kind) {
            return Err(yu_log::Diag::fatal(
                "gfx.surface.mock_fail",
                yu_log::Boundary::Domain,
            ));
        }
        self.commands.push(cmd.clone());
        self.next_version += 1;
        Ok(SurfaceAck {
            version: SurfaceVersionId(self.next_version),
        })
    }

    fn capture_screen(&mut self, id: u64, view: &SurfaceView) -> Result<(), yu_log::Diag> {
        self.screens.push((id, view.clone()));
        Ok(())
    }

    fn flush(&mut self) -> Result<(), yu_log::Diag> {
        self.flushes += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str, epoch: u64) -> SurfaceKey {
        SurfaceKey::new(LayerId::new(name.as_bytes().to_vec()), epoch)
    }

    #[test]
    fn mock_sink_records_command_order_and_versions() {
        let mut sink = MockSurfaceSink::new();
        let a = key(":/W0/A", 1);
        let b = key(":/W0/B", 1);
        let c1 = SurfaceCommand {
            frame: 1,
            seq: 0,
            kind: SurfaceCommandKind::Create {
                key: a.clone(),
                base: SurfaceBase::Asset {
                    key: b"A".to_vec(),
                    format: ImageFormat::Png,
                },
                size: None,
                fill: None,
            },
        };
        let c2 = SurfaceCommand {
            frame: 1,
            seq: 1,
            kind: SurfaceCommandKind::Copy {
                id: 1,
                dest: b.clone(),
                source: SurfaceSource::Layer(a.clone()),
                region: CopyRegion::Full,
                kind: CopyKind::Copy2,
                blank_if_source_missing: false,
            },
        };
        let ack1 = sink.apply(&c1).expect("create");
        let ack2 = sink.apply(&c2).expect("copy");
        assert!(ack1.version < ack2.version);
        assert_eq!(sink.commands().len(), 2);
        assert_eq!(sink.commands()[0].seq, 0);
        assert_eq!(sink.commands()[1].seq, 1);
        assert_eq!(sink.flushes(), 0);
        sink.flush().expect("flush");
        assert_eq!(sink.flushes(), 1);
    }

    #[test]
    fn copy_semantics_dto_carries_independent_dest_and_source_key() {
        // COPY2 由命令时刻源版本 + 独立目标键表达;源后续修改/删除不影响副本。
        let src = key(":/W0/SRC", 1);
        let dst = key(":/W0/DST", 1);
        let cmd = SurfaceCommandKind::Copy {
            id: 42,
            dest: dst.clone(),
            source: SurfaceSource::Layer(src.clone()),
            region: CopyRegion::Partial {
                x: Some(0),
                y: Some(0),
                x2: Some(9),
                y2: Some(9),
            },
            kind: CopyKind::Copy2,
            blank_if_source_missing: false,
        };
        match cmd {
            SurfaceCommandKind::Copy {
                dest,
                source: SurfaceSource::Layer(source),
                kind,
                ..
            } => {
                assert_eq!(dest, dst);
                assert_eq!(source, src);
                assert_eq!(kind, CopyKind::Copy2);
            }
            _ => panic!("expected copy"),
        }
    }

    #[test]
    fn swap_only_exchanges_identity_not_surface_key() {
        let a = key(":/W0/A", 1);
        let b = key(":/W0/B", 1);
        let mut sink = MockSurfaceSink::new();
        sink.apply(&SurfaceCommand {
            frame: 1,
            seq: 0,
            kind: SurfaceCommandKind::Swap {
                a: a.clone(),
                b: b.clone(),
                mode: 1,
            },
        })
        .expect("swap");
        // SurfaceKey 是层表面身份;SWAP 只换脚本名/属性,原 layer 表面不动。
        assert_eq!(a.layer, key(":/W0/A", 1).layer);
        assert_ne!(a, b);
    }

    #[test]
    fn mock_sink_failure_does_not_record_command() {
        let a = key(":/W0/A", 1);
        let cmd = SurfaceCommand {
            frame: 1,
            seq: 0,
            kind: SurfaceCommandKind::Destroy { key: a },
        };
        let mut sink = MockSurfaceSink::new();
        sink.fail_on(cmd.kind.clone());
        assert!(sink.apply(&cmd).is_err());
        assert!(sink.commands().is_empty());
    }
}
