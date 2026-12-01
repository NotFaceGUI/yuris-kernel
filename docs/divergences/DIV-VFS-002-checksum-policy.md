# DIV-VFS-002 · YPF 索引负载哈希失配:官方不拒绝启动,旧内核判 Fatal

- **状态**: fixed(默认 `compat-mode=auto` → 严格优先;严格模式仍可显式选择)
- **范围**: `yu-vfs::YpfSource::verify_payload_hash`;所有经 `Project` 打开
  YPF 的读路径(VM 脚本、资产、声音、补丁/密钥识别)。
- **发现**: 2026-12-01,第三方西语翻译补丁(仅 `bn.ypf`,无 exe)在
  官方引擎可启动,本内核报 `TableMissing` + `Unimplemented[vfs.ypf.checksum]`。

## 现象与证据

补丁包结构完全可解析:YPF v0x1F4、238 条、Meta22、名字 key 0xC9、
索引在 0x29DA 闭合;`yst00148.ybn` 解压后是合法 `YSTB+`(72 字节)。

逐条核对索引 `payloadHash` 与存储字节 MurmurHash2:

- 7 条系统脚本(`yscfg/yst/yse/yst_list/ysc/ysv/ysl`,翻译不会改动)
  完全匹配;
- 231 条场景脚本全部失配,例如
  `yst00148.ybn` 索引 `0xA9C50482` vs 实际 `0xA4320698`
  (xxh32 `0x6A4235EA` 也不等;解压后内容的 murmur2 同样不等)。

索引里存的是**原版负载**的哈希:补丁工具替换了负载,但没有(或刻意没有)
重算索引。补丁 zip 只含 `bn.ypf`,依赖官方 exe 启动 —— 官方读取路径显然
不据此拒绝启动。

## 官方行为

未直接抓 trace;由补丁分发形态反证:若官方在 boot 读路径强制校验,
该补丁在官方 exe 上不可能启动。`payloadHash` 更可能是打包/校验工具字段,
而非运行时完整性门禁。

## 内核旧行为

`verify_payload_hash` 对失配直接返回
`Unimplemented[vfs.ypf.checksum]`,Fatal,导致 boot 在
`ysbin/yst00148.ybn` 处拒绝启动。这比官方严格。

## 修法

- `yu-vfs`:新增 `ChecksumPolicy { Strict, Loose }`;
  `YpfSource::open_with_policy` 接受策略。宽松模式失配**只告警**
  (每数据源首个 warn,其余 debug)并继续读取真实补丁字节。
  `YpfSource::open` 保持严格默认(工具/测试行为不变)。
- `yu-engine`:新增跨平台参数 `CompatMode { Auto, Strict, Loose }`
  (`EngineOptions.compat`),`Auto` = 先严格 boot、失败再宽松 boot。
  `Project` 携带校验策略,`open_source()`/`mount()`/密钥/补丁识别等
  出口自动继承。
- 宿主入口:CLI `--compat-mode`(run/desktop/serve)、Android JSON
  `compat_mode` + Intent extra + 设置界面 + Tyranor schema。

## 回归

- `crates/yu-vfs/tests/equivalence.rs::payload_hash_mismatch_is_tolerated_in_loose_mode`
  (宽松读取补丁字节;严格同包仍失败:
  `payload_hash_mismatch_is_unimplemented_not_silent`)。
- 真实补丁包:
  - `--compat-mode strict` → 复现 `Unimplemented[vfs.ypf.checksum]`;
  - `--compat-mode loose|auto` → boot 通过,headless 渲染 1 帧
    (`viewport 1152x720`,RGBA sha256 `5093c7d6…`;仅缺未随补丁提供的
    `cgsys` 资产)。
- `cargo test -p yu-vfs` 全通过;`cargo build --workspace --all-targets` 通过。
