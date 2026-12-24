# 给一个游戏生成 text profile（人/AI 流程）

profile 是**每作一份**的工具元数据，只给 `yu-cli export` 和 validator 用；
runtime hook 不读它。没有 profile 时导出器是 raw 模式：不导角色表，不猜
`es.CHAR.NAME`、`「『（`、`≪／≫`、`／`。

> 这份流程对应 **“分析并生成 profile（推荐）”** 模式。AI 必须先问用户选哪种
> 模式（分析生成 / 复用已有 profile / raw / 数据层），不能默认 raw，也不能
> 不说明后果就直接开始。

> 原则：**只写观测到的值**。观测不到就 `null`，并写进 `unresolved`；
> 不允许拿别的游戏的值来凑。

## 0. 复制模板

```bash
cp references/eris-profile.template.json <out>/game-profile.json
```

先只填“候选结构”，不要填具体标记：

```json
{
  "schema": "yuris-text-pipeline-1",
  "source": "ai",
  "adapter": "eris",
  "codec": null,
  "script_codec": null,
  "name_api": "es.CHAR.NAME",
  "mark_api": "es.CHAR.NAME.MARK.SET",
  "arg_mapping": { "match": 0, "name": 1, "cg": 2 },
  "marks": [],
  "two_part": null,
  "ruby": null
}
```

`char_def`、`text_define`、`two_part`、`ruby` 全部先留 `null`。

## 1. 拆包/列目录

```bash
# 先看虚拟目录
yu-cli unpack <game> --list

# 拆编译脚本
yu-cli unpack <game> .tmp/unpacked --path ysbin --name-codec cp932

# 如果有 SDK 散盘脚本，也拆
yu-cli unpack <game> .tmp/unpacked --path data/script --name-codec cp932
```

找名字表和 ruby 定义：

```bash
find .tmp/unpacked -iname '*char*' -o -iname '*define*' -o -iname '*userdefine*'
grep -a -n 'CHAR.NAME'    .tmp/unpacked 2>/dev/null | head
grep -a -n 'T(36,25'      .tmp/unpacked 2>/dev/null | head
grep -a -n 'RUBY.STR.SET' .tmp/unpacked 2>/dev/null | head
```

说明：

- `char_def` 不是必需。商业包通常只有 `.ybn`，角色表仍可由 exporter 按
  `name_api` 结构从编译脚本里提取。
- 如果只有 `.ybn`，`grep -a` 可能只能找到 ASCII 标签名，找不到
  `$T(36,25..27)` 的具体值；那就把 `ruby` 留 `null`，写进 `unresolved`。
- 不要因为别的作品叫 `キャラ名定義.txt` 就假设本作也有。

## 2. 导出探针（关键循环）

```bash
yu-cli export <game> .tmp/profile-probe \
  --format translate-json \
  --text-profile <out>/game-profile.json
```

看输出：

```bash
python - <<'PY'
import json
v = json.load(open('.tmp/profile-probe/translate.json', encoding='utf-8'))
print('characters:', len(v['characters']))
print('pipeline:', json.dumps(v['meta'].get('text_pipeline'), ensure_ascii=False))
print('marks:', json.dumps(v['meta'].get('character_marks'), ensure_ascii=False))
for c in v['characters'][:8]:
    print(repr(c['match']), '|', repr(c['name']))
PY
```

按结果改 profile：

| 现象 | 含义 | 怎么改 |
|---|---|---|
| `characters > 0`，`match`/`name` 正常 | `name_api` + 参数位置对 | 保留 |
| `characters == 0` | API 名或参数位置不对 | 换 `name_api` 变体，或交换 `match`/`name`，再探针 |
| `character_marks` 非空 | `mark_api` 正确，这些是实际识别符号 | 把实际值填进 `marks` |
| `character_marks` 为空 | `mark_api` 不对，或本作没注册 | 看正文行尾符号；**不要**直接填 `「『（` |
| 某些 `match` 含 `／` | 有二段名 | 把该字符填进 `two_part.separator` |
| 所有 `match` 都不含 `／` | 没观测到二段名 | `two_part: null` |
| 正文样本出现 `U+FFFD` 或乱码 | script 的 `codec` 不对 | 改 `codec`（`gbk`/`utf8`/…）再探针 |
| `ruby` 仍是 `null` | 还没找到定义 | 保持 null；validator 会跳过 ruby 检查 |

`meta.character_marks` 是导出器从编译脚本实际观测到的；`marks` 是 profile
的断言。确认后把观测值写进 profile，profile 才自包含。

## 3. 填 `char_def` / `text_define` / `ruby`

如果找到纯文本名字表，路径必须是**挂载数据根下的虚拟路径**，和
`yu-cli unpack --list` 显示的键一致；SDK 散盘工程是
`script/UserDefine/...`，不是 `data/script/...`：

```json
"char_def": "script/UserDefine/キャラ名定義.txt"
```

如果找到 `$T(36,25..27)`：

```bash
grep -a -n 'T(36,25\|T(36,26)\|T(36,27)' <extracted-file>
```

把实际值填进去：

```json
"ruby": { "open": "≪", "mid": "／", "close": "≫" }
```

三个标记都必须**恰好一个字符**（官方 `es.TX.RUBY.STR.SET` 会拒绝其它长度）。
找不到就 `null`，不要复制别作的 `≪／≫`。

## 4. 收尾

1. `source` 改成 `ai`（AI 生成）或 `manual`（人工）。
2. `confidence` 只写真正核过的字段：
   ```json
   "confidence": { "name_api": "high", "arg_mapping": "high", "marks": "high", "ruby": "low" }
   ```
3. 所有没核过的写进 `unresolved`：
   ```json
   "unresolved": [
     "text_define not found in the pack; ruby left null",
     "char_def path not present; characters come from compiled scripts"
   ]
   ```
4. 再跑一次导出探针，`characters`/`marks` 必须和填 profile 时一致。
5. 用最终 profile 导出并校验（需要预编译运行时格式时再 pack-translation）：
   ```bash
   python scripts/validate_translate.py <out>/translate.json
   yu-cli pack-translation <game> <out>/translate.json --patch original
   ```

## 5. 模板改造速查

| 情况 | 改哪里 |
|---|---|
| 标准 ERIS 编译包 | `name_api`/`mark_api` 不动，`arg_mapping` 0/1，`marks: []` 先探针 |
| `characters=0` | 换 `mark_api` 写法，或交换 `match`/`name`，或检查 `codec` |
| GBK/UTF-8 汉化构建 | `codec` 改 `gbk` / `utf8`；profile 的 `codec` 优先于 auto |
| 正文 GBK、基础角色表/框架标记仍是 CP932 | 设 `script_codec: "cp932"`，正文 `codec: "gbk"`；`cn`/`tw` 变体仍用各自 variant codec |
| 有纯文本名字表 | 填 `char_def` 虚拟路径（用 `/`） |
| 有 ruby 定义文件 | 填 `text_define` 和 `ruby` |
| 没有 ruby 定义 | `ruby: null` + `unresolved` |
| 出现二段名(如 `？？？／叶`) | 填 `two_part.separator` |
| 名签串在第 2 个参数 | 交换 `arg_mapping.match` / `name` 后再探针 |

`arg_mapping.cg` 目前只记录，exporter 只用 `match`/`name`。

## 6. 给 AI 的现成提示词

```text
你在为一个 YU-RIS 游戏生成 text_pipeline profile。

1. 运行:
   yu-cli unpack <game> --list
   yu-cli unpack <game> .tmp/unpacked --path ysbin --name-codec cp932
2. 复制 references/eris-profile.template.json 到 <out>/game-profile.json。
   先只填候选字段: name_api=es.CHAR.NAME,
   mark_api=es.CHAR.NAME.MARK.SET, arg_mapping={match:0,name:1,cg:2},
   codec=null。char_def/text_define/two_part/ruby 先留 null。
3. 运行:
   yu-cli export <game> .tmp/profile-probe --format translate-json \
     --text-profile <out>/game-profile.json
4. 读取 .tmp/profile-probe/translate.json，检查:
   - characters 数量和前几个 match/name
   - meta.character_marks
   - meta.text_codec 和正文样本是否有 U+FFFD/乱码；若正文是
     GBK/UTF-8 而 auto 选错，把 codec 改成正确值再探针
   - 是否有 match 含二段分隔符
5. 只把观测到的值填进 marks / two_part / char_def / text_define / ruby。
   观测不到就留 null，并写进 unresolved。
6. 再跑一次导出探针，确认 characters/marks 不变。
7. 输出: profile JSON、characters 数、marks、二段名情况、ruby 来源、
   confidence、unresolved。
不要假设别作的标记或文件名。
```

## 7. 常见失败

| 现象 | 原因 | 修法 |
|---|---|---|
| `characters=0` | `name_api` 错或参数交换 | 用探针循环调整 |
| 名签一直空 | `arg_mapping.name` 指到了 CG/空参数 | 交换/调整参数 |
| 二段名前缀漏进正文 | 没填 `two_part.separator` | 填实际分隔符 |
| validator 不查 ruby | `ruby: null` | 找 `$T(36,25..27)`，或接受跳过 |
| validator 报本作没有的标记 | `marks` 抄了别作 | 用观测到的 `character_marks`，或 `marks: []` |
| 导出了但游戏仍日文 | 启动没带 `--translate` | `yu-cli run ... --translate ...` |
| 改了 JSON 但 `.yusub` 没变化 | 未重新打包（`.yusub` 是生成物） | 校验后重跑 `yu-cli pack-translation` |
| `.yusub` 运行时报编码不一致 | 打包与运行 `--patch` 不同 | 两边统一 `--patch` 后重打包 |
| `.yusub` 加载报 `fmt.magic`/截断 | 文件损坏或被手工改动 | 从 `translate.json` 重新打包，勿手改二进制 |

## 8. 边界

- profile 只影响 export/validator，**runtime 不读**。
- 名字表、二段名、ruby 的语义在工具层；runtime 只按坐标替换字符串。
- 要去掉 runtime，需要数据层回写 YSTB/YPF；当前 `unpack` 只读，不重建。
