# DIV-RT-089 · 存档缩略图块布局按 5xx 商业族(500..=555)统一:A=1680/+0x88

- 状态:**fixed(2026-12-17;`<game-a>` 0.554 官方存档 + 0.500 0.500 官方 exe 二进制审查)**
- 优先级:高(0.554 干净目录写 A=1600,官方 LOAD 硬校验 `A==0x690` 拒收;531/553 等同族版本同样受影响)
- 发现日期 / 方式:2026-12-17 / 主人在 `<game-a>`(YU-RIS 0.554)实测官方读不了内核存档;存档块对比 + 0.500 exe 反汇编

## 1. 现象

- `<game-a>` 官方 `save00001.sd` DNO=3 `btype=1`: `A=1680 B=90852`(w/h@+0x88=201/113,容器 `0x1e0`)。
- 内核写入的 0.554 存档在**目录里已有官方存档**时能从盘上学习到 `A=1680`;
  干净目录启动时 `SemanticProfile::save_image` 只有精确 `555` 为 `V555`,
  0.554 落回容器档案 `profile_for(0x1E0)` = `LAYOUT_0495`(`A=1600/+0x78`),
  官方 0.554 LOAD 硬校验 `A==0x690` 拒收。

## 2. 官方证据

- 0.554 官方 0.554 官方 exe LOAD 图像块分支硬校验 `A==0x690`(1680)。
- 0.500 0.500 官方 exe(YU-RIS 0.500)LOAD 图像块解析 VA `0x475a88`:
  - `0x475aa9: mov esi, [edi]`;`0x475aab: cmp esi, 0x690`;
    `0x475ab1: jne 0x475bbb` → `push 1; push 0x1a64e; call ...`
    (与 0.479/0.495 同型 File Check Error 路径);
  - 通过后把 `A` 段拷到栈缓冲,`0x475b1a..0x475b35` 从
    `[esp+0xa8]/[esp+0xac]`(描述符 `+0x88/+0x8c`)读宽高,
    写入层 `+0x88/+0x8c` 并镜像 `+0xf0/+0xf4`。
  - 即 0.500 与 554/555 使用同一 `LAYOUT_V555` 描述符。
- 0.500 `save/` 盘上现有样本(195 块、`0x1e0`、有 DNO=1024)都没有 DNO=3:
  这些文件是 2026-11-24/27 测试链路产生,脚本未调用缩略图保存,不构成
  “0.500 用 A=1600”的反证。
- `556/600` 不在 `500..=555` 族内且无样本,继续 `ContainerProfile`。

## 3. 修法

- `crates/yu-rt/src/semantics.rs::from_yscm_version`:
  `save_image = if v555(= is_v555_family_version(version), 500..=555) { V555 } else { ContainerProfile }`。
- `crates/yu-engine/src/engine.rs`:保留 `save_image == V555` 时注入
  `LAYOUT_V555` 覆盖,不比较版本号。
- `crates/yu-rt/src/semantics.rs` 测试:500/501/553/554/555 → `V555`;
  556/600 → `ContainerProfile`;`is_v555()` 精确 555 判据不变。
- 勘误 `DIV-RT-079` 原“0.500 保持 ContainerProfile”条目。

## 4. 回归

```text
cargo test -p yu-rt --lib semantics
  semantics::tests::sjis_mode_follows_yscm_version ... ok (2 passed)
```
