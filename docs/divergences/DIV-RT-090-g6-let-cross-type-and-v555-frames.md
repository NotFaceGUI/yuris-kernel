# DIV-RT-090 · G6 取证:变量写路径动态类型标签、v555 调用帧与跨版本重定位(2026-12-20)

- 状态:**partial(证据已补;实现按 Phase 3 §6 保守方案落地)**
- 关联:`DIV-GFX-108`(G6 open 项)、`docs/v2-rewrite-report-2026-12-20.md` §5/§14.1、`DIV-RT-077`
- 证据基线:官方 0.495 SDK `yu-ris.exe` SHA-256 `4f5eefa3…` 静态反编译
  (`<side-repo>/workbench/analysis/decomp/`)。

## 1. `LET` 跨类型语义(0.495 静态证据)

三个赋值函数分别对应变量槽的三种动态类型标签:

- `FUN_00463d10`(`00463d10_FUN_00463d10.c`,220 B):写槽位 `+1 = 1`(INT),
  释放/重分配 `+0x30` 的 `i64` 元素数组(`operator_new(*(+0x28) * 8)`),
  并以 `param_2/param_3`(64 位整数)填满全部元素。
- `FUN_00463c30`(`00463c30_FUN_00463c30.c`,221 B):写 `+1 = 2`(FLT),
  重分配 `+0x34` 的 8 字节浮点数组并填满。
- `FUN_00463a84`(`00463a84_FUN_00463a84.c`,427 B):写 `+1 = 3`(STR),
  释放并重分配 `+0x38` 指针数组与 `+0x3c` 长度数组(`u16`),逐元素分配
  `param_3` 字节并复制。

结论:
1. 官方**写路径按 RHS 类型选择赋值函数并改写槽位动态类型标签**,不是按
   YSV 声明类型 `coerce_to` 固定转换;旧 `value.rs` 文档「写时改类型标签并
   重填整个数组」与反编译一致。
2. 读路径再做类型转换(旁线 `00427d56`/`00426d7e` 整数/浮点口味;
   `DIV-RT-077` 已记录 v555 int 目标截断行为)。
3. 本仓库现有 `VariableStore::write` 仍按声明类型 `coerce_to`(旧测试与
   `DIV-RT-077` 均按此口径);**Phase 3 不在本轮切换存储语义**:
   任务书 §5.6 要求先按 G6 结论选保守方案——新增/执行路径不改跨类型、
   错误/诊断顺序,Plan IR LET 继续调用同一 `store.write`(等价 oracle),
   若后续切到动态标签需单独立项并补全存档/跨类型 golden。
4. 残余:普通 `LET @int = 3.7` 的官方结果应为 FLT 槽(读回整数时再截断),
   与当前 INT 槽截断结果在"跨类型赋值后读回"可见差异;已记 blocker。

## 2. v555 `gosub_frames` / `SCRIPTPOS`

- 官方 0.495 `SCRIPTPOS` 线格式(`scriptpos.rs` 已逐字节取证)只含
  IF/GOSUB/LOOP 控制帧的 `if_depth/loop_depth/return_pc/script_id`、
  `text_line`、`pc`、脚本名,不含参数/返回值数组;0.480+ 为 `u8` GOSUB
  计数无尾部字节,0.479 为 `u16` + 尾部 u8。
- 内核旧实现有共享 `ExecState.frames` 与 v555 独立 `other::State.gosub_frames`
  两套栈,且后者不在 `apply_scriptpos` 中被截断,存在读档后参数帧残留风险。
- 本轮把 v555 三组参数/返回值(`V555Frame`)并入共享 `GosubFrame.v555`,
  `other_op_gosub/return`、`other/sysvar.rs`、`_PINT` 写路径统一读写同一
  调用帧栈;`apply_scriptpos` 重建 `st.frames` 后 v555 参数帧自然清空
  (与线格式不含参数一致),消除了双栈不同步。
- 零成本验证:`cargo test -p yu-rt --test fixture` → 168 passed / 7 ignored
  (含 `other_runtime_top_level_return_survives_to_caller`、
  `other_pint_survives_nested_gosub`、`other_gosub_pstr_is_visible_through_system_var_slot`、
  `task_scrip_pos_restores_full_exec_state`、`task_scrip_pos_accepts_legacy_eight_byte_kernel_blob`)。
- 残余:v555 官方二进制未做 `SCRIPTPOS` 逐字节对拍(旁线仅有 0.495 反编译);
  v555 参数帧在 `TASK SCRIPTPOS` 读档后的官方恢复行为仍以线格式推断(参数
  不在线格式中 ⇒ 读档后为默认值),未取证 v555 是否另有私有扩展。

## 3. 跨版本 0.479/0.474/0.555 重定位

- 本轮没有对 0.479/0.474/v555 build 进行函数地址重定位;代码/文档未把
  0.495 地址外推到其它版本:所有新证据只引用 0.495 静态地址并注明
  「跨版本需按 build 指纹重定位」。
- 已有版本门控:`SemanticProfile`、`sysvar_abi` 指纹族、`scriptpos_wire`
  存档容器代、`save_image` 5xx 家族;G6 跨版本重定位仍 open,需要各 build
  的官方二进制/trace 才能闭合。

## 4. 未解决 blocker

1. 普通变量跨类型写语义与 `VariableStore` 固定类型模型不一致(见 §1.4);
   需官方运行态 trace 或微场景确定,并更新存档/变量测试。
2. v555 `SCRIPTPOS` 官方行为无二进制对拍(见 §2 残余)。
3. 0.479/0.474/v555 地址重定位未做(见 §3)。
