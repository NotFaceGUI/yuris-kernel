# YUSUB v1 · 预编译翻译二进制格式

> 关联讨论:Issue #19(预编译二进制翻译格式,消除掌机启动期 `translate.json` 解析开销)。

`translate.json`(`yuris-translate-1` / `yuris-translate-2`)面向**翻译编辑与交换**;
YUSUB(`.yusub`,魔数 `YSUB`)面向**运行时直接装载**。

YUSUB 序列化的是 `yu-engine::translation::load` 的**输出**(已按目标 codec 编码的
`TranslationTable` 坐标表 + 合并后的 `TunnelTable`),而不是输入 JSON。
JSON 解析、坐标去重、源码双字节对碰撞扫描、SJIS 隧道码分配与逐条字符串编码全部移到
离线打包期执行一次;运行时只做严格边界检查的二进制解码和 `insert_*` 建表。

本格式是**增量能力,不替代 `translate.json`**:

- 运行时开关只有一个:`EngineOptions::translate` / CLI `--translate` /
  Android `run-config.json` 的 `"translate"`。是否装载翻译与文件采用哪种格式是
  两件正交的事:开关决定是否装载,装载器内部按文件内容适配格式。
- 格式适配规则(`yu-engine::translation::load`):文件带 `.yusub` 扩展名**或**
  内容前 4 字节为 `YSUB` 魔数时走 YUSUB 解码,其余按 `translate.json` 处理。
  `yu-cli run`、`serve`、`--mode desktop`、`case` 以及 Android `run-config.json`
  全部自动受益,不需要新增参数或修改宿主 Java/Kotlin 代码。

## 1. 为什么需要预编译格式

在 Nintendo Switch 等掌机(Cortex-A57、Horizon 分配器、SD/RomFS I/O)上,为约
7.1 MB、3.8 万条目的 `translate.json` 建表会带来数秒级阻塞启动(实测约 6 s)。开销
集中在四步:

1. 极简手写 JSON 解析器构建 owned DOM(`BTreeMap<String, Value>`),产生数十万次
   `String` 与 `BTreeMap` 节点分配;
2. `Pending` / `BTreeSet<PendingTarget>` 排序、跨 `base`/`cn`/`tw` 坐标去重;
3. 为避让源码已有 CP932 双字节对,扫描全部脚本体窗口载荷、`ysv` 字符串初值和
   外置剧本文件(涉及封包读取与解压);
4. 逐字符 `encode_char`、隧道查表和 `Vec<u8>` 拷贝建表。

在 *euphoria* 约 7.1 MB(紧凑 7,096,800 B)的同一份数据上,社区分支的 YUSUB 产物为
**2,257,413 B**(约 2.26 MB,约为紧凑 JSON 的 1/3;再经 zlib -9 压缩约 1.0 MB),可完整内嵌
进二进制或资源包;Apple Silicon 桌面 release 下,YUSUB 解码建表耗时约毫秒到十几毫秒级,
且完全省去启动期游戏数据扫描 I/O。

## 2. 设计原则

- **纯字节进出、显式小端**:所有整数用 `u8`/`u16`/`u32`/`u64` 小端编码,无对齐填充,
  不做结构体指针强转(`yu-rt` 为 `#![forbid(unsafe_code)]`)。ARM64、x86_64 与任何未来
  目标字节布局完全一致。
- **单一字符串池**:译文编码字节、宏名和剧本路径集中存放在文件尾部字符串池,正文
  记录只写 `(offset, length)`(相对池起点)。没有逐条长度头或 NUL 终止符。
- **确定性字节输出**:写出前对所有坐标排序(WORD/调用点按 `(script_id, pc)`,字面量按
  `(script_id, pc, window)`,剧本按归一化 `(file, line)` 与 `seq`,调用参数/字面量段按
  `arg`/`segment`,隧道按码对升序),因此同一逻辑表不论 `FxHashMap` 迭代顺序如何都产出
  逐字节相同的文件。
- **自描述隧道与摘要校验**:文件内直接存合并后的全部 `(码对, 字符)` 映射和码对口径的
  FNV-1a 64 位摘要。加载时经 `TunnelTable::from_pairs` 重建正反向表并核对摘要,因此
  即使打包环境带 `sjis_ext.bin`,运行时也不再需要单独分发该文件。摘要口径说明见 §5。
- **严格校验、损坏显式报错**:所有切片与正文游标检查 `checked_add` 与声明边界;正文读取
  游标被限制在 `pool_offset` 之前,绝不会跨进字符串池越界读。任何畸形字节只返回 `Diag`,
  不 panic。错误码复用 `yu-format::code` 已登记码(`fmt.magic`、`fmt.version`、
  `fmt.truncated`、`fmt.limit`、`fmt.count`、`fmt.ybn.args`、`fmt.ybn.key`、
  `fmt.codec.invalid`、`fmt.codec.name`),不新增未注册码域。
- **运行时行为与 `insert_*` 完全一致**:加载时通过 `TranslationTable` 公开的
  `insert_word` / `insert_call` / `insert_literal` / `insert_scenario` 重建表,自动维护
  `scenario_files`、`literal_sites` 索引和路径归一化,因此命中统计(`TranslationStats`)、
  `literals_for` 与 `lookup_scenario` 语义与 JSON 装载完全相同。

## 3. 二进制布局

所有整数为小端,无对齐填充。文件 = **44 字节定长头** + **正文区** + **字符串池**。

### 3.1 文件头(44 字节)

| 偏移 | 大小 | 类型 | 字段 | 含义 |
|---:|---:|---|---|---|
| 0 | 4 | `[u8; 4]` | `magic` | ASCII `YSUB`(`0x59 0x53 0x55 0x42`) |
| 4 | 4 | `u32` | `version` | 格式版本,当前为 `1` |
| 8 | 4 | `u32` | `default_codec` | 显示编码 ID:`0`=CP932,`1`=GBK,`2`=Big5,`3`=CP949,`4`=CP1252,`5`=UTF-8 |
| 12 | 8 | `u64` | `tunnel_digest` | 隧道表码对摘要(`0` 表示无隧道表) |
| 20 | 4 | `u32` | `tunnel_count` | 隧道 `(码对, 码位)` 记录条数 |
| 24 | 4 | `u32` | `word_count` | WORD 记录条数 |
| 28 | 4 | `u32` | `call_group_count` | 调用点组数 |
| 32 | 4 | `u32` | `literal_group_count` | 字面量组数 |
| 36 | 4 | `u32` | `scenario_count` | 剧本行记录条数 |
| 40 | 4 | `u32` | `pool_offset` | 字符串池起始字节偏移(= `44 + 正文区字节数`) |

### 3.2 正文区(`44 .. pool_offset`)

各节按下列顺序紧排,记录条数取自文件头,无节级头。

**1. 隧道映射** — `tunnel_count` 条 × 6 字节:

| 大小 | 类型 | 字段 |
|---:|---|---|
| 1 | `u8` | `pair[0]`(CP932 前导字节) |
| 1 | `u8` | `pair[1]`(尾字节) |
| 4 | `u32` | Unicode 标量值 |

**2. WORD 表** — `word_count` 条 × 16 字节:

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `script_id` |
| 4 | `u32` | `pc` |
| 4 | `u32` | `offset`(相对字符串池) |
| 4 | `u32` | `length`(编码后的字节数) |

**3. 调用点组** — `call_group_count` 个变长组:

组头 12 字节:

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `script_id` |
| 4 | `u32` | `pc` |
| 4 | `u32` | `entry_count`(`n`) |

随后 `n` 条参数项,每项 12 字节(按 `arg` 升序):

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `arg`(0 起字符串参数下标) |
| 4 | `u32` | `offset`(相对字符串池) |
| 4 | `u32` | `length` |

**4. 字面量组** — `literal_group_count` 个变长组:

组头 14 字节:

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `script_id` |
| 4 | `u32` | `pc` |
| 2 | `u16` | `window` |
| 4 | `u32` | `entry_count`(`n`) |

随后 `n` 条段项,每项 12 字节(按 `segment` 升序):

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `segment` |
| 4 | `u32` | `offset` |
| 4 | `u32` | `length` |

**5. 剧本行** — `scenario_count` 个变长行:

行头 16 字节:

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `file_offset`(UTF-8 归一化相对路径在字符串池中的偏移) |
| 4 | `u32` | `file_length` |
| 4 | `u32` | `line`(1 起物理行号) |
| 4 | `u32` | `unit_count`(`n`) |

随后 `n` 条单元,每条 **23 字节**(写出前按 `seq` 升序排列):

| 大小 | 类型 | 字段 |
|---:|---|---|
| 4 | `u32` | `seq`(行内 0 起单元序号) |
| 1 | `u8` | `kind`:`0` = `UnitKind::Text`,`1` = `UnitKind::Macro` |
| 2 | `u16` | 保留字段,写出恒为 `0`(保持固定 23 字节步长) |
| 4 | `u32` | `name_offset`(大写宏名,文本单元为空) |
| 4 | `u32` | `name_length` |
| 4 | `u32` | `bytes_offset`(编码后单元文本) |
| 4 | `u32` | `bytes_length` |

### 3.3 字符串池(`pool_offset .. 文件尾`)

原始字节直接拼接。所有 `(offset, length)` 都相对 `pool_offset` 计算(绝对位置为
`pool_offset + offset`),要求 `offset + length` 在 `checked_add` 后不超过池长度。
装载结束后,正文游标必须**恰好停在 `pool_offset`**,否则视为计数与记录流不自洽。

## 4. 离线打包与运行

### 4.1 打包命令

```bash
yu-cli pack-translation <project-root> <translate.json> [out.yusub] \
  [--patch auto|original|gbk|big5|cp949|cp1252|utf8|tunnel] \
  [--data PATH] [--script-key HEX]
```

示例:

```bash
# 1) 与平时一样导出/翻译/校验 translate.json(见 docs/translation-workflow.md)
yu-cli export "<project>" "<out>" --format translate-json
python .agents/skills/yuris-translation/scripts/validate_translate.py "<out>/translate.json"

# 2) 离线预编译;省略 out.yusub 时默认写到 <out>/translate.yusub
yu-cli pack-translation "<project>" "<out>/translate.json" --patch original

# 3) 直接运行;--translate 一个开关同时接受 .json 与 .yusub
yu-cli run "<project>" --patch original --translate "<out>/translate.yusub"
yu-cli run "<project>" --mode desktop --translate "<out>/translate.yusub"
yu-cli serve "<project>" --translate "<out>/translate.yusub"
```

Android 无需修改 Java/Kotlin 代码:在 `run-config.json`(或 intent extra)中把
`"translate"` 指向 `.yusub` 文件的绝对路径即可。桌面端界面导入入口仍以 JSON
编辑/校验流程为主,预编译产物通常由打包脚本生成后直接配置路径使用。

`pack-translation` 的行为细节:

- `--patch` 缺省为 `auto`(按工程产物自动识别),内部调用与运行期完全相同的
  `PatchSelection::profile` 和 `translation::load`。因此**打包时的 `--patch`、工程根
  数据、脚本密钥要与运行时的实际配置对应**,这样源码双字节对避让扫描与 `sjis_ext.bin`
  合并结果才和真实运行环境一致。
- 若打包工程带有 `sjis_ext.bin` 或既有隧道配置,合并后的隧道表会完整内嵌进 `.yusub`,
  运行端不再依赖外置 `sjis_ext.bin` 路径。
- 写出文件前,工具会自动做一次 `Yusub::from_bytes` 解码再重编码的逐字节往返自检;
  不一致则拒绝产出文件。
- 输入文件若带 `YSUB` 魔数或 `.yusub` 扩展名会直接报错(防止把二进制当 JSON 重打包)。
- 输出目录不存在时会自动创建。

### 4.2 编解码选择与 UIF 规则保留

YUSUB 里的文本字节在打包时已经按 `default_codec` 编码完毕,因此运行期会做**编码一致性
检查**:

- 文件的 `default_codec` 与当前 `PatchProfile::text_default` 相同时:用文件内的
  `default` 与合并隧道表替换显示编码配置,**以 `profile.display()` 为底保留 UIF 的
  `transform` 文本变换规则**(这样 `.yusub` 与 UIF 补丁并用时不会丢失 UIF 替换规则),
  补丁字体、`tuning.font_fallback` 自动开启等既有行为完全不变。
- 不一致时:明确报错并提示两边编码名,指引使用匹配 `--patch` 重新打包或改用
  `translate.json`。内核**不会**把 GBK 编码字节硬塞给 CP932 显示层,也不会对显式给出的
  `.yusub` 静默回退到别的文件。
- 显式使用 `.yusub` 扩展名但内容损坏、魔数/版本/摘要不符时,同样直接报错并给出具体
  原因(`fmt.magic` / `fmt.version` / `fmt.ybn.key` 等),不会静默当成 JSON 解析后给出
  令人困惑的 JSON 语法错误。

### 4.3 错误诊断速查

| 现象 / 错误码 | 常见原因 | 处理方式 |
|---|---|---|
| `fmt.magic` 不是 YUSUB 文件 | `.yusub` 后缀里实际存了 JSON 或文本 | 用 `yu-cli pack-translation` 重新生成 |
| `fmt.version` 不支持的 YUSUB 版本 | 文件由更新/更旧的格式版本生成 | 用当前版本 `yu-cli` 重新打包 |
| `fmt.codec.name` 未知 `default_codec` | 头字段损坏 | 重新打包;检查文件是否被修改 |
| `fmt.ybn.key` 隧道表摘要不符 | 文件损坏,或手工拼接了不同来源字节 | 重新打包,勿手工改动二进制 |
| `fmt.truncated` / `fmt.limit` / `fmt.ybn.args` / `fmt.count` | 文件被截断、计数与正文长度不符、字符串池切片越界、非法 `kind` 标签 | 重新完整拷贝或打包文件 |
| `fmt.codec.invalid` 非法 Unicode 码位 | 隧道区含代理项或 `> 0x10FFFF` 的值 | 重新打包 |
| 运行期提示“YUSUB 编译期显示编码是 X,当前补丁显示编码是 Y” | `--patch` 与打包时的编码路线不一致 | 统一两边的 `--patch`,或换用对应编码打包的 `.yusub` |

## 5. 实现位置与摘要口径说明

- 二进制编解码:`crates/yu-rt/src/translation/yusub.rs`(`yu_rt::translation::yusub::Yusub`)。
  放在 `TranslationTable` 所在的 `yu-rt`,可直接读取表的内部 map 做确定性排序序列化,
  无需为序列化放宽 `TranslationTable` 字段可见性;crate 依赖关系不变(`yu-rt` 本就依赖
  `yu-format` 的 `Codec`/`TunnelTable`/`UnitKind`/`Diag`)。
- 引擎装载与离线打包:`crates/yu-engine/src/translation.rs`
  - `load(path, profile, source, aux, script_key)`:唯一文件装载入口,内部按魔数/扩展名适配;
  - `load_yusub(bytes, profile)`:从字节装载并检查 codec、保留 UIF `transform`;
  - `pack_yusub(json_bytes, profile, source, aux, script_key)`:离线打包并自检,返回
    `(字节, TranslationReport)`。因为 `TranslationTable` 存的是编码后坐标数据,JSON 中的
    `characters`/`choices` 来源区分在坐标层已合并进 `call_sites`,所以 `load_yusub` 的
    `report.characters`/`report.choices` 为 `0`(调用点总数见 `call_sites`),`tunnel_chars`
    在内嵌模式下为合并隧道表的总条数;`words`/`literals`/`scenario_lines`/`encoded_bytes`
    均为实际生效表的计数。
- CLI 子命令:`crates/yu-cli/src/pack_translation.rs`。

关于隧道摘要口径:上游 `TunnelTable::from_bytes`(解析 UTF-16LE `sjis_ext.bin`)的
`digest()` 是对原始 UTF-16LE 字节做 FNV-1a,而 `TunnelTable::from_pairs` 是对排序后的
`(码对 ++ UTF-8 字符)` 序列做 FNV-1a。YUSUB 在写出时不直接采用未扩展的 `from_bytes`
摘要,而是始终从 `tunnel.pairs()` 重新构造一次 `from_pairs` 表取摘要;加载侧同样用
`from_pairs` 重建并比对该摘要。因此即使文件只内嵌了原始 `sjis_ext.bin` 映射,也能正常
通过校验,不会误报摘要不符。

## 6. 存档与隧道稳定性说明

- YUSUB 的隧道码分配在打包时固定,同一 `.yusub` 多次启动的隧道映射完全一致,不会因源码
  目录里临时增删文件而改变分配结果(这是相比 `translate.json` 每次启动重算隧道的一个
  附加收益)。
- 但如果修改译文后**重新打包**成新的 `.yusub`,新分配顺序仍可能变化;与 `translate.json`
  相同,换翻译构建后复用旧存档里已写入的隧道文本仍需注意 `docs/translation-workflow.md`
  §4 的已知限制。
