# DIV-RT-086 · `GO` 跳出 IF/LOOP 块未重置块深度,64 层早退后误报 `rt.nesting`

- 状态:**fixed(2026-12-03)**
- 优先级:高(真实商业样本 Fatal)
- 影响面:`crates/yu-rt/src/vm/handlers/control.rs`(`GO`/`IF`/`IFEND`/`IFBREAK`)、
  `crates/yu-rt/src/other/gosub.rs`、`crates/yu-rt/src/vm.rs`(`LabelTarget`)
- 样本:`<game-b>`(v494);脚本 `data\script\eris\button\es_button.yst`、
  `ysbin/yst00130.ybn`
- 关联:issue #8

## 1. 现象

`<game-b>` 读到中段后任意推进文本,Fatal:

```text
code: rt.nesting
detail: IF 嵌套超过上限:当前 64,引擎上限 64
location: data\script\eris\button\es_button.yst:es.ScenarioScript@1706 (IF)
```

`pc1706` 处的静态块深度只有 5(IF1690 → IF1691 → IF1706 等),
说明栈上已有 59 帧不是本次静态嵌套产生的。

## 2. 根因

官方 `GO` 在跳转时**重设块深度**,本实现只改 `pc`/`base_a`,没有同步
截断 `if_stack`/`loops`。

编译器把 `GO #End` 当“跳出 IF 块”的早退用(目标标签在 IFEND 之后),
被跳过的 IFEND 不会执行。官方靠 `GO` 设深度把这段块帧丢弃;本实现
把它们留在栈上,每条早退漏一帧。

真实样本:

- `es_button.yst`(script 0)4 条 GO:`pc427`/`430`/`1095`/`1479`,
  每条下一条都是 `IFEND`;
- `yst00130.ybn` 33 条 GO,按静态深度累计,一次跑完可漏 48 帧;
- 叠加之前章节后,任务在 `es_button.yst` pc1706 压到第 64 帧。

## 3. 官方行为(REA)

### 3.1 GO

v494(`<game-b>` exe)与 0.495 SDK 为同一段指令,仅地址平移:

```text
v494  0x4456e0  movsx eax, byte [edx+0xe]   ; 标签 base_a
      0x4456e4  movsx edx, byte [edx+0xf]   ; 标签 base_b
      0x4456e8  mov [esi+0x3e], al          ; task 块深度 A
      0x4456eb  mov [esi+0x244], dl         ; task 循环深度 B
      ; GOSUB 深度 > 0 时加当前帧保存的 base_a/base_b
      0x445724  cmp eax, 0x40; jge 报错
      0x44572d  cmp edx, 0x40; jge 报错
0.495 0x4458a0..0x4458e7 同构(整体 +0x1c0)
```

即:

```text
base_a = 标签 base_a + 当前 GOSUB 帧.base_a(调用点)
base_b = 标签 base_b + 当前 GOSUB 帧.base_b(调用点)
```

GOSUB 帧只保存调用点深度、跳转本身不改深度(0.495 `0x4459c4`;
帧写入 `0x445c10`/`0x445c23`)。

### 3.2 上限随版本变化

| 版本 | GO/IF 上限 | 证据 |
|---|---|---|
| 0.292 | **16(0x10)** | GO `0x2eba8`;手册 `if.html`「最大16回」 |
| 0.450 | 64(0x40) | GO `0x35c31`;IF `0x36642`;手册「最大64回」 |
| 0.466 | 64 | GO `0x37329`;IF `0x37e62` |
| 0.479 | 64 | GO `0x3ec9a`;IF `0x3f77a` |
| 0.495 | 64 | GO `0x4458e4`;IF `0x446323` |
| v494 | 64 | 与 0.495 GO 逐指令同构 |
| v555 / v500 | 64 | GO `0x428f4` / `0x72e28` |

官方 IF 是「压帧后新深度 `>= 0x40` 报错」、IFEND 再 `dec`;所以本次
`当前 64` 的报错点在官方同样会 Fatal —— **上限不是本实现的加严**。

### 3.3 标签基址实测

`ysl.ybn` 的标签记录 `base_a`/`base_b` 在所有已采样本里都是 0
(官方 ERIS 项目 1941 条、`<game-b>` 2132 条),所以 `GO #End` 的效果
= 把深度恢复到 **GOSUB 进入点**的深度(通常 0)。

## 4. 修法

- `op_go`:按官方公式计算目标深度,`>= NEST_LIMIT` 报 `rt.nesting`,
  否则截断 `if_stack`/`loops`,再把 `base_a` 交给 `jump_to`。
  跨脚本 GO 同路径。
- `op_if`:压帧后 `base_a = if_stack.len()`(引擎 `task+0x3e++`)。
- `op_ifend`:弹帧后同步 `base_a`(引擎 `task+0x3e--`)。
- `if_break_to`:`base_a = 截断后的 if_stack.len()`;IFBREAK 保留目标层
  时不再写目标层的进入基址(旧实现少 1)。
- `GOSUB`(共享与 `other` 两条路径):跳转传当前 `base_a`,不再用
  `label.base_a` 覆盖(官方 GOSUB 不改深度)。
- `LabelTarget` 补 `base_b`,GO 才能实现官方 base_b 公式。

## 5. 回归

- `fixture::control::go_early_exits_do_not_accumulate_if_frames`:
  80 条 `IF → GO #End` 早退,修复前第 64 条后 Fatal,修复后深度回到 0。
- `fixture::control::go_inside_gosub_keeps_caller_block_depth`:
  调用方在 IF+LOOP 内 GOSUB,被调脚本 `GO #End` 后 RETURN,
  调用方 IFEND/LOOPEND 正常配对。
- `cargo test -p yu-rt`(带 `YURIS_SAMPLE_ERIS_YSBIN` / `YURIS_SAMPLE_ERIS_ROOT`):
  全部通过(含 ERIS 启动链 E2E)。

## 6. 残余

- 上限仍硬编码 64:0.292 工程官方上限是 16,需按 ysc/引擎版本取上限。
- IF/GOSUB 的边界检查比官方宽松一层(官方新深度 `>=64` 即报,本实现
  允许 64 帧/64 次调用后才报)，与本次根因无关，另立条目对齐。
- `GO` 跳到「比当前更深的静态块」时本实现无法补齐块帧;已采样本标签
  基址全 0，不会触发。
- 旧实现写出的 SCRIPTPOS 可能携带泄漏的 IF 帧；受污染存档读入后深度
  从高位开始，需用官方存档或修复后新存档复验。
