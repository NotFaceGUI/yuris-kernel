# DIV-RT-085 · `SAVE[FILE]`/`SAVE[MEM]` 后未释放块快照,主存档块泄漏进 `kidoku.sd`

- 状态:**fixed(2026-11-29)**
- 影响面:`crates/yu-save/src/state.rs`(`flush` / `save_mem` 的预约表生命周期)
- 样本:`<v555-sample-sl>`(v555;真名见 AGENTS.md)
- 关联:`DIV-RT-063`(带下标左值)、`DIV-RT-075`(DNO=1024 内存包)

## 1. 现象

官方引擎读取本内核写出的 `<v555-sample-sl>` 存档时,在脚本
`e5871875e8266bcf8ba053740dc91815`(s194)第 475 行报:

```text
格納先の変数の配列次元数が違います。
```

本内核自己读同一份 `kidoku.sd` 也报同类诊断:

```text
LOAD 类型/维数不符:目标 @6687 = INT[800],块 = INT[16,256]
```

## 2. 根因

`SaveState::flush` 写盘后只清了 `staged_dnos` / `staged_blocks`,**没有清
`reservations`**。`SaveState::save_mem` 同样只清 staged 集合。于是:

1. 玩家先做一次主存档,预约了 DNO=1..200(含 `@1180 Int[16,256]` 在 DNO=5);
2. `SAVE[FILE=save00001.sd]` 写盘,块快照仍留在 `reservations`;
3. 之后 `SAVE[FILE=kidoku.sd]` 把**主存档的全部块**一起写出;
4. kidoku 的 DNO=5 是 `@1180 [16,256]`,而读档脚本第 475 行把它读进
   `@6687 [800]` → 维数不符,官方拒绝读档。

对照证据:

- 干净启动的本内核 `kidoku.sd` = **4 块**(DNO 1001–1004);
- 官方 v555 样本 `kidoku.sd`(Kouboku/Erewhon 全 CG 存档)= **1 块**;
- 跑过主存档后的本内核 `kidoku.sd` = **200 块**(把主存档块全带进来)。

官方处理体 `FUN_00469ac0(-1)` 在 `SAVE[FILE]` / `SAVE[MEM]` 返回前释放
块缓冲(代码里原本的注释已经写明,只是实现漏了 `reservations`)。

## 3. 修法

- `SaveState::flush`:成功写盘后 `reservations.clear()`,与 `staged_*`
  一起释放;下一次 `SAVE[FILE]` 只写新窗口的预约。
- `SaveState::save_mem`:序列化到内存槽后同样 `reservations.clear()`。
- 同一写盘窗口内的重复 DNO 检查仍由 `staged_dnos` 负责(带 MEM 的
  0.481/0.494/0.500/0.555 表返回错误 -1,不覆盖前一块)。

## 4. 回归

- `state::flush_releases_blocks_before_next_file`:主存档 DNO=5 写完后,
  第二个文件只含自己的 DNO=1,主存档文件仍保留 DNO=5。
- `state::mem_99999_pack_is_written_to_next_file_save_only`:修正旧断言
  (系统存档不得继承 `SAVE[MEM]` 之前的块)。
- `state::save_load_loop_records_reserve_flush_and_writes_back`:flush 后
  预约数改为 0。
- `cargo test -p yu-save`(带 `YURIS_SAMPLE_SDK0495` / `YURIS_SAMPLE_ERIS_ROOT`):
  **51 passed / 0 failed / 3 ignored**。

## 5. 残余

- 修复前写出的 `kidoku.sd`(200 块)本身仍是不合法的;需要让游戏重新
  触发一次 kidoku 保存,或删除旧文件后由本内核重写。
- 官方 `<v555-sample-sl>` 的 `kidoku.sd` 逐块内容仍缺样本;当前按“释放块缓冲、
  下一个文件只写新预约”的 REA 事实修复。
