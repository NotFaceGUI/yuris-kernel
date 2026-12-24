//! YUSUB v1:预编译翻译二进制容器(`TranslationTable` 的序列化视图)。
//!
//! 设计目标是**序列化翻译装载的输出,而不是输入 JSON**:显示 codec、隧道码
//! 分配、源码双字节对碰撞扫描与逐条字符串编码都在离线打包期完成,文件里只剩
//! 已编码字节坐标表与渲染所需的合并隧道表。运行时不再做 JSON DOM 解析、
//! 源码隧道扫描或 `encode_char`。
//!
//! 布局约定(全部小端,无对齐填充,不依赖结构体内存布局):
//!
//! - 44 字节定长头:魔数 `YSUB`、版本 `1`、显示 `codec_id`、隧道摘要
//!   (`TunnelTable::from_pairs` 口径)、五类记录计数、`pool_offset`。
//! - 正文区(`44..pool_offset`):隧道码对、WORD、调用点组、字面量组、
//!   剧本行依次紧排;记录内字符串只存相对字符串池的 `(offset, length)`。
//! - 字符串池(`pool_offset..文件尾`):原始字节拼接,无分隔符与对齐填充。
//!
//! 读取侧所有切片与正文游标都限制在声明边界内并检查 `checked_add` 溢出;
//! 任何损坏文件只返回 `Diag`,不 panic、不跨进字符串池越界读。

use yu_format::code;
use yu_format::scenario::UnitKind;
use yu_format::text::TunnelTable;
use yu_format::Codec;
use yu_log::{Boundary, Diag};

use super::{normalize_scenario_path, ScenarioUnit, TranslationTable};

/// 魔数 `YSUB`。
pub const MAGIC: &[u8; 4] = b"YSUB";
/// 当前格式版本。
pub const VERSION: u32 = 1;
/// 定长头字节数。
pub const HEADER_BYTES: usize = 44;

const HEADER_BYTES_U32: u32 = HEADER_BYTES as u32;

/// YUSUB 解码结果:已填好的坐标表、编译期显示 codec 与合并隧道表。
///
/// 隧道表即使只来自游戏自带 `sjis_ext.bin` 也已并入 [`Self::tunnel`],调用方
/// 直接用它替换显示配置的 `tunnel` 即可,不需要再读盘上的 `sjis_ext.bin`。
#[derive(Clone, Debug)]
pub struct Yusub {
    pub table: TranslationTable,
    pub default_codec: Codec,
    pub tunnel: Option<TunnelTable>,
}

impl Yusub {
    /// 把当前坐标表与显示配置序列化成确定性的 `.yusub` 字节。
    ///
    /// 同一逻辑表不受 `FxHashMap` 迭代顺序影响,输出逐字节一致:
    /// WORD/调用点/字面量按坐标升序,剧本按 `(归一化路径, 行号)` 升序,
    /// 组内参数/段/单元按 `arg`/`segment`/`seq` 升序,隧道按码对升序。
    /// `tunnel` 为空表时按无隧道表写出(`tunnel_digest = 0`、`count = 0`)。
    pub fn to_bytes(
        table: &TranslationTable,
        default_codec: Codec,
        tunnel: Option<&TunnelTable>,
    ) -> Result<Vec<u8>, Diag> {
        let mut words: Vec<_> = table
            .words
            .iter()
            .filter(|(_, bytes)| !bytes.is_empty())
            .collect();
        words.sort_by_key(|(key, _)| **key);
        let mut calls: Vec<_> = table
            .calls
            .iter()
            .filter(|(_, entries)| entries.iter().any(|e| !e.bytes.is_empty()))
            .collect();
        calls.sort_by_key(|(key, _)| **key);
        let mut literals: Vec<_> = table
            .literals
            .iter()
            .filter(|(_, entries)| entries.iter().any(|e| !e.bytes.is_empty()))
            .collect();
        literals.sort_by_key(|(key, _)| **key);
        let mut scenarios: Vec<(String, u32, Vec<ScenarioUnit>)> = table
            .scenarios
            .iter()
            .filter(|(_, units)| !units.is_empty())
            .map(|(key, units)| {
                let mut units = units.clone();
                units.sort_by_key(|unit| unit.seq);
                (normalize_scenario_path(&key.file), key.line, units)
            })
            .collect();
        scenarios.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));

        let tunnel_pairs: Vec<([u8; 2], char)> = tunnel
            .filter(|t| !t.is_empty())
            .into_iter()
            .flat_map(TunnelTable::pairs)
            .collect();
        let tunnel_digest = if tunnel_pairs.is_empty() {
            0
        } else {
            TunnelTable::from_pairs(tunnel_pairs.iter().copied())
                .map_err(|d| with_origin(d, b"yusub"))?
                .digest()
        };

        let mut pool = Pool::default();
        let mut body = Writer::default();

        for (pair, ch) in &tunnel_pairs {
            body.u8(pair[0]);
            body.u8(pair[1]);
            body.u32(u32::from(*ch));
        }
        for ((script_id, pc), bytes) in &words {
            body.u32(*script_id);
            body.u32(*pc);
            let (offset, length) = pool.push(bytes)?;
            body.u32(offset);
            body.u32(length);
        }
        for ((script_id, pc), entries) in &calls {
            let mut entries: Vec<_> = entries
                .iter()
                .filter(|entry| !entry.bytes.is_empty())
                .collect();
            entries.sort_by_key(|entry| entry.arg);
            body.u32(*script_id);
            body.u32(*pc);
            body.u32(u32_len(entries.len())?);
            for entry in entries {
                body.u32(entry.arg);
                let (offset, length) = pool.push(&entry.bytes)?;
                body.u32(offset);
                body.u32(length);
            }
        }
        for ((script_id, pc, window), entries) in &literals {
            let mut entries: Vec<_> = entries
                .iter()
                .filter(|entry| !entry.bytes.is_empty())
                .collect();
            entries.sort_by_key(|entry| entry.segment);
            body.u32(*script_id);
            body.u32(*pc);
            body.u16(*window);
            body.u32(u32_len(entries.len())?);
            for entry in entries {
                body.u32(entry.segment);
                let (offset, length) = pool.push(&entry.bytes)?;
                body.u32(offset);
                body.u32(length);
            }
        }
        for (file, line, units) in &scenarios {
            let (file_offset, file_length) = pool.push(file.as_bytes())?;
            body.u32(file_offset);
            body.u32(file_length);
            body.u32(*line);
            body.u32(u32_len(units.len())?);
            for unit in units {
                body.u32(unit.seq);
                body.u8(match unit.kind {
                    UnitKind::Text => 0,
                    UnitKind::Macro => 1,
                });
                body.u16(0);
                let (name_offset, name_length) = pool.push(&unit.name)?;
                body.u32(name_offset);
                body.u32(name_length);
                let (bytes_offset, bytes_length) = pool.push(&unit.bytes)?;
                body.u32(bytes_offset);
                body.u32(bytes_length);
            }
        }

        let body_size = u32_len(body.out.len())?;
        let pool_offset = HEADER_BYTES_U32
            .checked_add(body_size)
            .ok_or_else(|| err(code::LIMIT, "文件总大小超出 u32"))?;
        let mut out = Writer {
            out: Vec::with_capacity(
                usize_from_u32(pool_offset, "pool_offset")?.saturating_add(pool.bytes.len()),
            ),
        };
        out.raw(MAGIC);
        out.u32(VERSION);
        out.u32(codec_to_id(default_codec));
        out.u64(tunnel_digest);
        out.u32(u32_len(tunnel_pairs.len())?);
        out.u32(u32_len(words.len())?);
        out.u32(u32_len(calls.len())?);
        out.u32(u32_len(literals.len())?);
        out.u32(u32_len(scenarios.len())?);
        out.u32(pool_offset);
        out.out.extend_from_slice(&body.out);
        out.out.extend_from_slice(&pool.bytes);
        Ok(out.out)
    }

    /// 从 `.yusub` 字节重建 `TranslationTable`、显示 codec 与隧道表。
    ///
    /// 严格校验魔数、版本、codec ID、`pool_offset`、正文边界、字符串池切片、
    /// `UnitKind` 标签、Unicode 码位与隧道摘要。表通过公开的 `insert_*` 重建,
    /// 因此 `scenario_files`/`literal_sites` 缓存与命中统计行为和 `insert_*`
    /// 逐条插入完全一致。
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Diag> {
        if bytes.len() < 4 {
            return Err(truncated_at(0, 4, bytes.len(), "YUSUB 魔数"));
        }
        if &bytes[..4] != MAGIC {
            return Err(Diag::fatal(code::MAGIC, Boundary::Format)
                .at_data(b"yusub", 0)
                .with_detail("不是 YUSUB 文件(魔数不是 `YSUB`,若是 JSON 请确认未误改名)"));
        }
        if bytes.len() < HEADER_BYTES {
            return Err(truncated_at(0, HEADER_BYTES, bytes.len(), "YUSUB 文件头"));
        }
        let mut header = Reader::new(bytes, 0, HEADER_BYTES);
        header.take(4)?;
        let version = header.u32()?;
        if version != VERSION {
            return Err(Diag::fatal(code::VERSION, Boundary::Format)
                .at_data(b"yusub", 4)
                .with_detail(format!("不支持的 YUSUB 版本 {version}(当前支持 {VERSION})")));
        }
        let codec_raw = header.u32()?;
        let default_codec = codec_from_id(codec_raw)?;
        let tunnel_digest = header.u64()?;
        let tunnel_count = header.u32()?;
        let word_count = header.u32()?;
        let call_group_count = header.u32()?;
        let literal_group_count = header.u32()?;
        let scenario_count = header.u32()?;
        let pool_offset = usize_from_u32(header.u32()?, "pool_offset")?;
        if !(HEADER_BYTES..=bytes.len()).contains(&pool_offset) {
            return Err(err_at(
                code::LIMIT,
                40,
                format!(
                    "pool_offset={pool_offset} 不在 [{HEADER_BYTES}, {}] 范围内",
                    bytes.len()
                ),
            ));
        }

        let pool_bytes = &bytes[pool_offset..];
        let mut body = Reader::new(bytes, HEADER_BYTES, pool_offset);

        bounded_reserve(tunnel_count, body.remaining(), 6)?;
        let mut tunnel_pairs = Vec::with_capacity(usize_from_u32(tunnel_count, "tunnel_count")?);
        for _ in 0..tunnel_count {
            let pair = [body.u8()?, body.u8()?];
            let scalar = body.u32()?;
            let ch = char::from_u32(scalar).ok_or_else(|| {
                err_at(
                    code::CODEC_INVALID,
                    body.pos.saturating_sub(4),
                    format!("隧道表含非法 Unicode 码位 U+{scalar:04X}"),
                )
            })?;
            tunnel_pairs.push((pair, ch));
        }
        let tunnel = if tunnel_pairs.is_empty() {
            if tunnel_digest != 0 {
                return Err(err_at(
                    code::YBN_ARGS,
                    12,
                    "隧道表为空但 tunnel_digest 非 0",
                ));
            }
            None
        } else {
            let table =
                TunnelTable::from_pairs(tunnel_pairs).map_err(|d| with_origin(d, b"yusub"))?;
            if table.digest() != tunnel_digest {
                return Err(err_at(
                    code::YBN_KEY,
                    12,
                    format!(
                        "隧道表摘要不符:期望 {tunnel_digest:#018x},实际 {:#018x}(文件可能损坏或被截断拼接)",
                        table.digest()
                    ),
                ));
            }
            Some(table)
        };

        let mut table = TranslationTable::default();

        bounded_reserve(word_count, body.remaining(), 16)?;
        for _ in 0..word_count {
            let script_id = body.u32()?;
            let pc = body.u32()?;
            let offset = body.u32()?;
            let length = body.u32()?;
            let payload = pool_slice(pool_bytes, offset, length)?;
            table.insert_word(script_id, pc, payload.to_vec());
        }

        for _ in 0..call_group_count {
            let script_id = body.u32()?;
            let pc = body.u32()?;
            let entry_count = body.u32()?;
            bounded_reserve(entry_count, body.remaining(), 12)?;
            for _ in 0..entry_count {
                let arg = body.u32()?;
                let offset = body.u32()?;
                let length = body.u32()?;
                let payload = pool_slice(pool_bytes, offset, length)?;
                table.insert_call(script_id, pc, arg, payload.to_vec());
            }
        }

        for _ in 0..literal_group_count {
            let script_id = body.u32()?;
            let pc = body.u32()?;
            let window = body.u16()?;
            let entry_count = body.u32()?;
            bounded_reserve(entry_count, body.remaining(), 12)?;
            for _ in 0..entry_count {
                let segment = body.u32()?;
                let offset = body.u32()?;
                let length = body.u32()?;
                let payload = pool_slice(pool_bytes, offset, length)?;
                table.insert_literal(script_id, pc, window, segment, payload.to_vec());
            }
        }

        for _ in 0..scenario_count {
            let file_offset = body.u32()?;
            let file_length = body.u32()?;
            let line = body.u32()?;
            let unit_count = body.u32()?;
            let file_raw = pool_slice(pool_bytes, file_offset, file_length)?;
            let file = std::str::from_utf8(file_raw).map_err(|_| {
                err_at(
                    code::YBN_ARGS,
                    body.pos.saturating_sub(16),
                    "剧本路径不是合法 UTF-8",
                )
            })?;
            bounded_reserve(unit_count, body.remaining(), 23)?;
            let mut units = Vec::with_capacity(usize_from_u32(unit_count, "unit_count")?);
            for _ in 0..unit_count {
                let seq = body.u32()?;
                let kind = match body.u8()? {
                    0 => UnitKind::Text,
                    1 => UnitKind::Macro,
                    other => {
                        return Err(err_at(
                            code::YBN_ARGS,
                            body.pos.saturating_sub(1),
                            format!("未知 ScenarioUnit kind 标签 {other}(只支持 0=text / 1=macro)"),
                        ))
                    }
                };
                body.u16()?;
                let name_offset = body.u32()?;
                let name_length = body.u32()?;
                let bytes_offset = body.u32()?;
                let bytes_length = body.u32()?;
                let name = pool_slice(pool_bytes, name_offset, name_length)?.to_vec();
                let payload = pool_slice(pool_bytes, bytes_offset, bytes_length)?.to_vec();
                units.push(ScenarioUnit {
                    seq,
                    kind,
                    name,
                    bytes: payload,
                });
            }
            units.sort_by_key(|unit| unit.seq);
            table.insert_scenario(&normalize_scenario_path(file), line, units);
        }

        if body.pos != pool_offset {
            return Err(err_at(
                code::COUNT,
                body.pos,
                format!(
                    "正文游标停在 {},未恰好走到 pool_offset={pool_offset}(计数与实际记录不符)",
                    body.pos
                ),
            ));
        }

        Ok(Self {
            table,
            default_codec,
            tunnel,
        })
    }

    /// 表内场景单元总数与已编码载荷总字节数(供装载日志统计展示)。
    #[must_use]
    pub fn payload_totals(&self) -> (usize, usize) {
        let mut units = 0usize;
        let mut bytes = 0usize;
        for value in self.table.words.values() {
            bytes += value.len();
        }
        for list in self.table.scenarios.values() {
            units += list.len();
            bytes += list.iter().map(|u| u.bytes.len()).sum::<usize>();
        }
        for list in self.table.calls.values() {
            bytes += list.iter().map(|e| e.bytes.len()).sum::<usize>();
        }
        for list in self.table.literals.values() {
            bytes += list.iter().map(|e| e.bytes.len()).sum::<usize>();
        }
        (units, bytes)
    }
}

fn codec_to_id(codec: Codec) -> u32 {
    match codec {
        Codec::Cp932 => 0,
        Codec::Gbk => 1,
        Codec::Big5 => 2,
        Codec::Cp949 => 3,
        Codec::Cp1252 => 4,
        Codec::Utf8 => 5,
    }
}

fn codec_from_id(id: u32) -> Result<Codec, Diag> {
    match id {
        0 => Ok(Codec::Cp932),
        1 => Ok(Codec::Gbk),
        2 => Ok(Codec::Big5),
        3 => Ok(Codec::Cp949),
        4 => Ok(Codec::Cp1252),
        5 => Ok(Codec::Utf8),
        other => Err(err_at(
            code::CODEC_NAME,
            8,
            format!("未知 YUSUB default_codec ID {other}(合法值 0..=5)"),
        )),
    }
}

fn u32_len(len: usize) -> Result<u32, Diag> {
    u32::try_from(len).map_err(|_| err(code::LIMIT, format!("长度 {len} 超出 u32 可表示范围")))
}

fn usize_from_u32(value: u32, field: &str) -> Result<usize, Diag> {
    usize::try_from(value).map_err(|_| err(code::LIMIT, format!("字段 {field}={value} 超出 usize")))
}

fn bounded_reserve(count: u32, remaining: usize, stride: usize) -> Result<usize, Diag> {
    let count = usize_from_u32(count, "count")?;
    let needed = count
        .checked_mul(stride)
        .ok_or_else(|| err(code::LIMIT, "记录计数乘记录宽度溢出"))?;
    if needed > remaining {
        return Err(err(
            code::TRUNCATED,
            format!("剩余正文 {remaining} 字节不足以容纳 {count} 条记录(每条至少 {stride} 字节)"),
        ));
    }
    Ok(count)
}

fn pool_slice(pool: &[u8], offset: u32, length: u32) -> Result<&[u8], Diag> {
    let start = usize::try_from(offset).map_err(|_| err(code::LIMIT, "池偏移超出 usize"))?;
    let len = usize::try_from(length).map_err(|_| err(code::LIMIT, "池长度超出 usize"))?;
    let end = start
        .checked_add(len)
        .ok_or_else(|| err(code::LIMIT, "字符串池切片 offset+length 溢出"))?;
    pool.get(start..end).ok_or_else(|| {
        err_at(
            code::YBN_ARGS,
            start,
            format!("字符串池切片 [{start}, {end}) 超出池大小 {}", pool.len()),
        )
    })
}

fn err(code: &'static str, detail: impl Into<String>) -> Diag {
    Diag::fatal(code, Boundary::Format)
        .at_data(b"yusub", 0)
        .with_detail(detail)
}

fn err_at(code: &'static str, offset: usize, detail: impl Into<String>) -> Diag {
    Diag::fatal(code, Boundary::Format)
        .at_data(b"yusub", offset as u64)
        .with_detail(detail)
}

fn truncated_at(offset: usize, need: usize, have: usize, what: &str) -> Diag {
    err_at(
        code::TRUNCATED,
        offset,
        format!("{what} 截断:需要 {need} 字节,到文件尾只剩 {have} 字节"),
    )
}

fn with_origin(diag: Diag, origin: &[u8]) -> Diag {
    diag.at_data(origin, 0)
}

#[derive(Default)]
struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn raw(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    fn u8(&mut self, value: u8) {
        self.out.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], pos: usize, end: usize) -> Self {
        Self { bytes, pos, end }
    }

    fn remaining(&self) -> usize {
        self.end.saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Diag> {
        let next = self
            .pos
            .checked_add(len)
            .ok_or_else(|| err_at(code::LIMIT, self.pos, "读取偏移溢出"))?;
        if next > self.end || next > self.bytes.len() {
            return Err(truncated_at(self.pos, len, self.remaining(), "YUSUB 记录"));
        }
        let slice = &self.bytes[self.pos..next];
        self.pos = next;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, Diag> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Diag> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn u32(&mut self) -> Result<u32, Diag> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn u64(&mut self) -> Result<u64, Diag> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
}

#[derive(Default)]
struct Pool {
    bytes: Vec<u8>,
}

impl Pool {
    fn push(&mut self, data: &[u8]) -> Result<(u32, u32), Diag> {
        let offset = u32_len(self.bytes.len())?;
        let len = u32_len(data.len())?;
        let next = self
            .bytes
            .len()
            .checked_add(data.len())
            .ok_or_else(|| err(code::LIMIT, "字符串池长度溢出"))?;
        u32_len(next)?;
        self.bytes.extend_from_slice(data);
        Ok((offset, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translation::{TranslationStats, Value};

    fn sample_table() -> TranslationTable {
        let mut table = TranslationTable::default();
        table.insert_word(2, 30, b"world".to_vec());
        table.insert_word(1, 20, b"hello".to_vec());
        table.insert_word(1, 10, b"abc".to_vec());
        table.insert_call(5, 12, 1, b"name".to_vec());
        table.insert_call(5, 12, 0, b"match".to_vec());
        table.insert_literal(3, 7, 0, 1, b"seg1".to_vec());
        table.insert_literal(3, 7, 0, 0, b"seg0".to_vec());
        table.insert_literal(3, 7, 2, 0, b"win2".to_vec());
        table.insert_scenario(
            "Scenario\\Sub\\A.txt",
            4,
            vec![
                ScenarioUnit {
                    seq: 0,
                    kind: UnitKind::Macro,
                    name: b"LC".to_vec(),
                    bytes: b"line".to_vec(),
                },
                ScenarioUnit {
                    seq: 1,
                    kind: UnitKind::Text,
                    name: Vec::new(),
                    bytes: b"tail".to_vec(),
                },
            ],
        );
        table.insert_scenario(
            "./scenario/b.txt",
            1,
            vec![ScenarioUnit {
                seq: 0,
                kind: UnitKind::Text,
                name: Vec::new(),
                bytes: b"b1".to_vec(),
            }],
        );
        table
    }

    fn assert_tables_equal(expected: &mut TranslationTable, actual: &mut TranslationTable) {
        assert_eq!(expected.is_empty(), actual.is_empty());
        assert_eq!(expected.word_count(), actual.word_count());
        assert_eq!(expected.scenario_count(), actual.scenario_count());
        assert_eq!(expected.call_count(), actual.call_count());
        assert_eq!(expected.literal_count(), actual.literal_count());

        for &(script_id, pc) in &[(1, 10), (1, 20), (2, 30), (9, 99)] {
            assert_eq!(
                expected.lookup_word(script_id, pc),
                actual.lookup_word(script_id, pc)
            );
        }
        for &(script_id, pc, window) in &[(3, 7, 0), (3, 7, 2), (3, 7, 9)] {
            assert_eq!(
                expected.lookup_literals(script_id, pc, window),
                actual.lookup_literals(script_id, pc, window)
            );
        }
        assert_eq!(expected.literals_for(3, 7), actual.literals_for(3, 7));
        assert_eq!(expected.literals_for(9, 9), actual.literals_for(9, 9));
        for &(file, line) in &[
            ("scenario/sub/a.txt", 4),
            ("scenario/sub/a.txt", 5),
            ("scn/other.txt", 1),
            ("scenario/b.txt", 1),
        ] {
            assert_eq!(
                expected.lookup_scenario(file, line),
                actual.lookup_scenario(file, line)
            );
        }
        for arg in 0..4 {
            assert_eq!(
                expected.translate_call_arg(5, 12, arg, Value::Str(b"orig".to_vec())),
                actual.translate_call_arg(5, 12, arg, Value::Str(b"orig".to_vec()))
            );
        }
        assert_eq!(expected.stats(), actual.stats());
        assert_eq!(
            expected.stats(),
            TranslationStats {
                word_hits: 3,
                word_misses: 1,
                scenario_line_hits: 2,
                scenario_line_misses: 1,
                scenario_units: 3,
                call_hits: 2,
                call_misses: 2,
                ..TranslationStats::default()
            }
        );
    }

    #[test]
    fn roundtrip_preserves_lookup_and_stats() {
        let table = sample_table();
        let tunnel = TunnelTable::from_pairs([
            ([0xF0, 0x01], '这'),
            ([0xF0, 0x02], '们'),
            ([0x81, 0x40], '　'),
        ])
        .expect("tunnel");
        let bytes = Yusub::to_bytes(&table, Codec::Cp932, Some(&tunnel)).expect("to_bytes");
        let decoded = Yusub::from_bytes(&bytes).expect("from_bytes");

        assert_eq!(decoded.default_codec, Codec::Cp932);
        let decoded_tunnel = decoded.tunnel.as_ref().expect("decoded tunnel");
        assert_eq!(decoded_tunnel.encode_char('这'), Some([0xF0, 0x01]));
        assert_eq!(decoded_tunnel.encode_char('们'), Some([0xF0, 0x02]));
        assert_eq!(decoded_tunnel.len(), tunnel.len());

        let mut original = table;
        let mut rebuilt = decoded.table;
        assert_tables_equal(&mut original, &mut rebuilt);

        let reencoded = Yusub::to_bytes(&rebuilt, decoded.default_codec, decoded.tunnel.as_ref())
            .expect("re-encode");
        assert_eq!(bytes, reencoded, "二次编码必须逐字节一致");
    }

    #[test]
    fn insertion_order_does_not_change_bytes() {
        let a = sample_table();
        let mut b = TranslationTable::default();
        b.insert_scenario(
            "scenario/b.txt",
            1,
            vec![ScenarioUnit {
                seq: 0,
                kind: UnitKind::Text,
                name: Vec::new(),
                bytes: b"b1".to_vec(),
            }],
        );
        b.insert_word(1, 10, b"abc".to_vec());
        b.insert_call(5, 12, 0, b"match".to_vec());
        b.insert_literal(3, 7, 2, 0, b"win2".to_vec());
        b.insert_scenario(
            "scenario\\sub\\a.txt",
            4,
            vec![
                ScenarioUnit {
                    seq: 1,
                    kind: UnitKind::Text,
                    name: Vec::new(),
                    bytes: b"tail".to_vec(),
                },
                ScenarioUnit {
                    seq: 0,
                    kind: UnitKind::Macro,
                    name: b"LC".to_vec(),
                    bytes: b"line".to_vec(),
                },
            ],
        );
        b.insert_literal(3, 7, 0, 0, b"seg0".to_vec());
        b.insert_call(5, 12, 1, b"name".to_vec());
        b.insert_word(2, 30, b"world".to_vec());
        b.insert_word(1, 20, b"hello".to_vec());
        b.insert_literal(3, 7, 0, 1, b"seg1".to_vec());

        for codec in Codec::ALL {
            let x = Yusub::to_bytes(&a, codec, None).expect("a");
            let y = Yusub::to_bytes(&b, codec, None).expect("b");
            assert_eq!(x, y, "{codec:?} 下不同插入顺序应输出相同字节");
        }
    }

    #[test]
    fn sjis_ext_raw_digest_roundtrips_via_pairs_digest() {
        let mut raw = Vec::new();
        for ch in ['中', '文', '𠀀'] {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf).iter() {
                raw.extend_from_slice(&unit.to_le_bytes());
            }
        }
        let base = TunnelTable::from_bytes(&raw).expect("utf16le tunnel");
        let mut table = TranslationTable::default();
        table.insert_word(0, 0, b"x".to_vec());
        let bytes = Yusub::to_bytes(&table, Codec::Cp932, Some(&base)).expect("to_bytes");
        let decoded = Yusub::from_bytes(&bytes).expect("from_bytes");
        let decoded_tunnel = decoded.tunnel.expect("tunnel");
        for ch in ['中', '文', '𠀀'] {
            assert_eq!(decoded_tunnel.encode_char(ch), base.encode_char(ch));
        }
    }

    #[test]
    fn utf8_and_empty_tables_roundtrip() {
        let table = TranslationTable::default();
        for codec in Codec::ALL {
            let bytes = Yusub::to_bytes(&table, codec, None).expect("to_bytes");
            assert_eq!(bytes.len(), HEADER_BYTES);
            let decoded = Yusub::from_bytes(&bytes).expect("from_bytes");
            assert_eq!(decoded.default_codec, codec);
            assert!(decoded.tunnel.is_none());
            assert!(decoded.table.is_empty());
        }
    }

    #[test]
    fn rejects_malformed_inputs_without_panic() {
        let mut table = TranslationTable::default();
        table.insert_word(1, 2, b"abc".to_vec());
        let tunnel = TunnelTable::from_pairs([([0xF0, 0x01], '这')]).expect("tunnel");
        let good = Yusub::to_bytes(&table, Codec::Cp932, Some(&tunnel)).expect("to_bytes");

        assert!(Yusub::from_bytes(&[]).is_err());
        assert!(Yusub::from_bytes(b"YS").is_err());
        assert!(Yusub::from_bytes(&good[..20]).is_err());

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            Yusub::from_bytes(&bad_magic)
                .expect_err("magic")
                .code
                .as_ref(),
            code::MAGIC
        );

        let mut bad_version = good.clone();
        bad_version[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            Yusub::from_bytes(&bad_version)
                .expect_err("version")
                .code
                .as_ref(),
            code::VERSION
        );

        let mut bad_codec = good.clone();
        bad_codec[8..12].copy_from_slice(&99u32.to_le_bytes());
        assert!(Yusub::from_bytes(&bad_codec).is_err());

        let mut bad_digest = good.clone();
        bad_digest[12] ^= 0xFF;
        assert!(Yusub::from_bytes(&bad_digest).is_err());

        for bad_offset in [0u32, 43, u32::MAX] {
            let mut tampered = good.clone();
            tampered[40..44].copy_from_slice(&bad_offset.to_le_bytes());
            assert!(Yusub::from_bytes(&tampered).is_err());
        }

        let pool_offset = u32::from_le_bytes([good[40], good[41], good[42], good[43]]) as usize;
        assert!(pool_offset + 3 <= good.len());
        let mut bad_slice = good.clone();
        // 隧道对占 6 字节,第一个 WORD 记录的 offset/length 位于 44+6+8。
        bad_slice[58..62].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
        bad_slice[62..66].copy_from_slice(&8u32.to_le_bytes());
        assert!(Yusub::from_bytes(&bad_slice).is_err());

        let mut bad_count = good.clone();
        bad_count[24..28].copy_from_slice(&999u32.to_le_bytes());
        assert!(Yusub::from_bytes(&bad_count).is_err());

        // 所有前缀截断都必须报错而非 panic。
        for cut in 0..good.len() {
            assert!(
                Yusub::from_bytes(&good[..cut]).is_err(),
                "cut={cut} 不应成功"
            );
        }
    }

    #[test]
    fn rejects_bad_kind_and_non_utf8_scenario_file() {
        let mut table = TranslationTable::default();
        table.insert_scenario(
            "scenario/a.txt",
            1,
            vec![ScenarioUnit {
                seq: 0,
                kind: UnitKind::Text,
                name: Vec::new(),
                bytes: b"hi".to_vec(),
            }],
        );
        let good = Yusub::to_bytes(&table, Codec::Cp932, None).expect("to_bytes");
        let pool_offset = u32::from_le_bytes([good[40], good[41], good[42], good[43]]) as usize;

        // 剧本行头 16 字节后第一个 unit 是 seq(u32) + kind(u8)。
        let kind_at = HEADER_BYTES + 16 + 4;
        assert!(kind_at < pool_offset);
        let mut bad_kind = good.clone();
        bad_kind[kind_at] = 7;
        assert!(Yusub::from_bytes(&bad_kind).is_err());

        let mut bad_utf8 = good;
        bad_utf8[pool_offset] = 0xFF;
        assert!(Yusub::from_bytes(&bad_utf8).is_err());
    }

    #[test]
    fn rejects_tunnel_non_character_scalar() {
        let mut table = TranslationTable::default();
        table.insert_word(1, 1, b"a".to_vec());
        let tunnel = TunnelTable::from_pairs([([0xF0, 0x01], '这')]).expect("tunnel");
        let mut bytes = Yusub::to_bytes(&table, Codec::Cp932, Some(&tunnel)).expect("to_bytes");
        // 第一个隧道对码位在 44 + 2 = 46。
        bytes[46..50].copy_from_slice(&0x11_0000u32.to_le_bytes());
        assert!(Yusub::from_bytes(&bytes).is_err());
    }
}
