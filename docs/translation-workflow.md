# 翻译工作流(YU-RIS)

> 目标:用一份 `translate.json` 承载**角色表 + 正文**的原文与译文;翻译阶段不碰
> 游戏数据,导出/校验/注入各自独立。

## 1. 导出

```bash
# 先只读拆包/列目录,确认名字表与 ERIS 语法(不改游戏)
yu-cli unpack "<project>" --list
yu-cli unpack "<project>" "<unpacked>" --path ysbin --name-codec cp932

# 用 profile 导出角色表 + 正文
yu-cli export "<project>" "<out>" --format translate-json \
  --text-profile .agents/skills/yuris-translation/references/eris-profile.example.json
```

`--text-profile` 是**按游戏生成**的语义描述(`name_api`/`mark_api`/参数位置/
识别符号/ruby 标记/二段名分隔符)。不传 profile 时导出器进入 raw 模式:
不导角色表,不产生 `meta.text_pipeline`,也不猜任何 ERIS 默认标记。
profile 只影响导出与校验,运行期 hook 不读它;生成方法见
[`.agents/skills/yuris-translation/references/text-pipeline-profile.md`](../.agents/skills/yuris-translation/references/text-pipeline-profile.md)。

产物只有一个 `<out>/translate.json`(UTF-8,无 BOM):

- `characters`:profile `name_api`(ERIS 通常是 `es.CHAR.NAME`)的**匹配串**
  (arg0,正文行首的二段名,如 `？？？／叶`,可带括号)+ **名签显示串**(arg1)+
  运行期调用坐标(`script_id`/`pc`)+ 空译文槽;
  两个字符串语义不同,匹配串必须与正文前缀一致,名签串只负责名字窗显示;
- `choices`:`ES.SEL.SET`/`ES.CSEL.SET` 的选项字符串 + 调用坐标;
- `literals`:脚本字符串常量(按钮/菜单/对话框/提示 + 内部 ID),带
  `context`(`es.BT.NAME.SET`/`DIALOG`/`CG` 等)用于区分显示文本与资源/图层 ID;
- `text`:编译脚本 `WORD` 正文 + 外置剧本正文,每条带稳定 key;
- 不含 `literals.csv`、`text.csv`、人读副本。

字段与坐标见
[`.agents/skills/yuris-translation/references/schema.md`](../.agents/skills/yuris-translation/references/schema.md)。

## 2. 翻译(AI skill)

仓库自带一个可分发的翻译 skill:

```text
.agents/skills/yuris-translation/
├── SKILL.md                     # 触发词/流程/角色统一/剧情规则
├── references/schema.md         # translate.json 字段规范
├── references/style-guide.md    # 例子:名字、说话人、控制符、编码
├── references/profile-generation.zh.md  # profile 生成/模板改造
└── scripts/validate_translate.py
```

**skill 强制先问模式**,AI 不得默认 raw 或直接开翻:

1. 分析并生成 profile(**推荐**);
2. 复用已有 profile;
3. raw 模式(只翻正文,名字/二段名/ruby 不处理);
4. 数据层回写(本 skill 不做,转其它工具)。

只有用户选完模式,才进入导出/翻译。

- `.agents/skills/` 可整目录复制到其它 AI 工具的 skills 目录,或复制到
  `~/.agents/skills/` 供全局使用。
- Skill 的硬规则:
  - 先翻 `characters`,建立 `(variant, 匹配串 match) -> 译文匹配串` 词汇表;
  - 正文行首前缀必须是 `match_translation` + 该游戏 profile/`meta.character_marks`
    注册的识别符号;`name_translation` 只影响名字窗,不能拿来拼正文前缀;
  - 一旦填了某个角色的 `match_translation`,所有以该 `match` 开头的
    正文条目都必须同时填译文;留空会保留旧前缀,匹配会断;
  - 二段名(如 `？？？／叶`)必须保留 profile 配置的分隔符和右段;
  - ruby 保留 profile 配置的标记与分隔符,不要压平成普通文本;
  - 只填 `translation` / `match_translation` / `name_translation`;
  - 不改 `key`/`meta`/`codec`/坐标,不合并/拆分行;
  - 保留 `\n`/`\r`/`%s`/`$VAR` 等控制符,保留 `【】「」『』（）` 等标记;
  - `cn` = 简体(通常 GBK),`tw` = 繁体(通常 Big5);`cp932` 条目翻中文
    需要 GBK/Big5 补丁或 CP932 载体字/隧道方案,不能静默产出不可编码文本。

## 3. 校验

```bash
python .agents/skills/yuris-translation/scripts/validate_translate.py \
  "<out>/translate.json"
```

可选参数:

| 参数 | 作用 |
|---|---|
| `--codec auto|cp932|gbk|big5|cp949|cp1252|utf8|none` | 覆盖每条目的 codec;`none` 跳过编码检查 |
| `--allow-unencodable` | 编码失败降为 warning |
| `--strict` | 空译文视为 error |
| `--max-ratio 2.0` | 译文/原文长度比 warning 阈值 |
| `--mark 「` | 覆盖识别符号;可重复 |
| `--ruby-open/--ruby-mid/--ruby-close` | 覆盖 profile 的 ruby 标记(profile 无值则跳过 ruby 检查) |
| `--two-part-separator` | 覆盖 profile 的二段匹配串分隔符(profile 无值则跳过) |

识别符号/ruby/二段分隔符来自 `meta.text_pipeline`(导出时由 profile 写入),
识别符号还可回退到 `meta.character_marks`。校验器**没有内置默认标记**;
profile 与 CLI 都没有时,相关语义检查跳过并给出 warning。

检查项:

- schema / 数组类型 / `meta.counts` 与条目数一致;
- `key` 在 characters + choices + text 内全局唯一;
- 角色表译文非空(警告)、`match` 的括号对在译文中保留;
- 正文说话人前缀与角色词汇表一致;
- 控制符多重集一致、不新增换行;裸剧本正文不得引入 `//`/`/*`/行首 `#`/`\`;
- 按条目 codec 检查可编码性(CP932 默认按运行期隧道估算;`--no-cp932-tunnel`
  恢复严格检查);角色名、选项、literals 同样检查;
- 固定布局 UI 标签若原文全角、译文引入半角 ASCII(字母/数字/空格)则 warning
  (会破坏按全角字格居中);
- 长度比异常 warning。

退出码:有 ERROR = 1,仅 warning = 0。

## 4. 运行时注入(已接线)

`--translate` 是唯一的运行时翻译开关,同时接受 `translate.json` 和离线预编译的
`.yusub` 二进制文件(按 `YSUB` 魔数或 `.yusub` 扩展名自动适配格式):

```bash
yu-cli run "<project>" --translate "<out>/translate.json"
yu-cli serve "<project>" --translate "<out>/translate.json"
yu-cli run "<project>" --mode desktop --translate "<out>/translate.json"

# 预编译格式(格式规范见 docs/formats/yusub.md):
yu-cli pack-translation "<project>" "<out>/translate.json" --patch original
yu-cli run "<project>" --patch original --translate "<out>/translate.yusub"
```

Android 在 `run-config.json`(或 intent extra)里给 `"translate": "<绝对路径>"`
(同样支持指向 `.yusub`)。

`translate.json` 与 `.yusub` 的分工:

- `translate.json` 是**交换与编辑格式**:翻译、校验、改词都在它上面进行,运行时每次启动
  都要做 JSON 解析、坐标去重、源码双字节对扫描与隧道分配。
- `.yusub` 是**预编译运行格式**:由 `yu-cli pack-translation` 把上述编码与合并后的隧道表
  一次性算好存成二进制(体积通常只有 JSON 的约 1/3,可进一步压缩内嵌),启动时直接解码
  建表,省去启动期 JSON 解析和全游戏源码扫描 I/O,适合掌机等启动敏感平台与正式打包发布。
- 打包时的 `--patch`(显示编码)必须与运行时实际生效的显示编码一致;不一致或 `.yusub`
  损坏时明确报错,不静默回退。`.yusub` 会保留当前补丁的 UIF 文本变换(`transform`)规则。
  详细二进制布局与排查见 [`docs/formats/yusub.md`](formats/yusub.md)。

替换范围(只替换文件内条目,文件外文本不动):

| 条目 | 入口 | 坐标 |
|---|---|---|
| `text.source=word` | `op_word` | `(script_id, pc)` |
| `text.source=scenario` | v555 `TEXT[FILE]` 写 LET 之前 | `(file, line, seq)` |
| `characters` | `GOSUB` 字符串参数 | `(script_id, pc, arg 0/1)`;arg0=匹配串,arg1=名签显示串 |
| `choices` | `GOSUB` 字符串参数 | `(script_id, pc, arg)` |
| `literals` | 脚本字符串常量(`0x4D` 记录) | `(script_id, pc, window, segment)` |

`characters` 的两个参数不能互换:arg0(`match`)是 `es.CHAR.NAME.SEARCH`
逐行前缀匹配用的脚本文字,arg1(`name`)只写名字窗。二段名保留在 arg0,
`match_translation` 必须与正文前缀逐字一致。

编码:

- 目标 codec = 当前补丁的显示 codec(`--patch auto|original|gbk|big5|cp949|cp1252|utf8|tunnel`)。
- GBK/Big5/CP949/CP1252 直接编码;不可编码字符装载期报错。
- UTF-8 直接写 UTF-8 字节,不需要隧道表。
- CP932 优先直接编码,其余字符分配到 SJIS 隧道码;装载器保留游戏自带
  `sjis_ext.bin` 映射、扫描脚本体/变量初值/外置剧本里已出现的双字节对后
  追加新码,并把扩展表同时交给 VM 与渲染器。隧道码仍是脚本可按前导字节
  步进的双字节,`STRLEN`/`_strmid`/剧本 lexer 不需要换 codec。
- 翻译模式自动打开系统字体缺字回退(`tuning.font_fallback`)。

启动日志会打印 `translate: words=… scenario_lines=… characters=… choices=…
tunnel=+… bytes=…`;`nativeStatus` 返回命中/未命中统计。

数据层回写(改写封包)仍是另一条路线,未接线;本文件只覆盖运行时 hook。

已知限制:

- 只替换 `translate.json` 内条目;UI 字面量、动态 `_` 文本、`DIALOG` 等
  不在文件内,保持原文。
- CP932 隧道容量约 3400 个唯一非 CP932 字符(官方分配算法);不足装载期报错。
- 行内/裸剧本文本不能含 `//`、`/*`,也不能以 `#` 或 `\` 开头(会改变 DSL
  结构);运行时会拒绝该条替换并保留原行。
- `literals` 只应翻译显示类条目;`■SAVE`/`■Page01`/图层与资源名等内部 ID
  不能翻,否则会破坏查找。
- 固定字格 UI 要保持全角宽度类别;半角 `E-mote`/数字/空格会让按钮文字偏移。
- 预渲染图片按钮(常见于底部系统栏 `セーブ/ロード/...`)不在脚本文本里,
  文本 hook 改不了,需要替换 UI 素材。
- v555 预烘焙字形页(`fnt_s20_nNN`)覆盖的字形不随隧道扩展;这类构建的
  译文仍受原字库限制。
- 译文会进入 `$_TEXT`/回想/存档;换翻译表后旧存档里的隧道码可能失效。
- 多语文件只有一套目标 codec;运行时若不做全局 codec 切换,不能同时正确
  显示 cn/tw 两套译文。

## 5. 编码速查

| 条目 codec | 目标语言 | 注意 |
|---|---|---|
| `gbk` | 简体中文 | 避免繁体专用字、生僻扩展汉字 |
| `big5` | 繁体中文 | 避免简体专用字、emoji |
| `cp949` | 韩文 | UHC/EUC-KR 扩展;避免只能以韩文/Hanja 表示范围外的字符 |
| `cp1252` | 西班牙语等西欧语言 | Windows-1252 单字节;0x80–0x9F 扩展区与 Latin-1 不同 |
| `utf8` | 本地化发行版(任意语言) | 全 Unicode 可编码,不需要隧道表 |
| `cp932` | 日文原版 | 运行时 hook 会直接用 CP932 能表示的字,其余分配新隧道码(容量约 3400 个唯一非 CP932 字符) |
| `cp932` + `text_tunnel` | 日文原版(扩展字) | 既有映射保留,新中文继续追加;数据层补丁仍受既有表限制 |

`translate.json` 本身始终是 UTF-8;最终注入时按**当前补丁的显示 codec**编码,
条目 `codec` 只用于多语条目的优先级选择。校验脚本会把第一条不可编码字符报出来
(CP932 默认按运行期隧道估算容量)。
