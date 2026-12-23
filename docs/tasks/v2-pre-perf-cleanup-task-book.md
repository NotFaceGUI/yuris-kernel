# v2 前序阶段残留清理与路径简化遗漏审计任务书（草案）

> 状态：**执行中（2026-12-23，未提交工作区）**：批次 A 审计/基线完成；批次 B/C 主体已落地并补回归测试（见 PROGRESS `V2-PRE-PERF-BC` / `V2-PRE-PERF-REVIEW`）；随后落地首批实测性能优化 H-01/H-02/H-03 并完成 H-14/H-17 部分热点（字体 cmap 缓存、亚像素 Normal 合成，见 PROGRESS `V2-PRE-PERF-H01-H03-H14-H17`）；正确性门禁仍 **RED**（`cf119ae` 后 golden/显示列表/ops 漂移，主人已豁免不更新 golden/期望，退出条件 2 未满足）；`H-07`/`H-01`/`H-02`/`H-03` 验收完成，`H-09`/`H-11`/`H-14`/`H-15`/`H-17`/`H-21` 部分完成/验收未完成，其余未勾项保留原因与下一步。
> 一句话目标：**先收拾之前 Phase 0–5 没做完的问题，再审查路径简化还有哪些遗漏/未收口的抽象负担，在保持官方语义正确的前提下继续清理，为后续真正性能攻坚腾出预算。**
> 本任务**不是** Phase 5 性能攻坚本身：不做算法/线程池/GPU timestamp/帧跳过时间片等专项优化；只在清理与审计过程中记录可量化收益点和后续性能候选。
> 证据基线：`docs/tasks/v2-surface-direct-delete-task-book.md` §8 未勾选项、`PROGRESS.md` 的 `V2-P6-R0/R2`、`V2-SURFACE-DIRECT-1`、`V2-VM-REDUNDANCY-1~4`、`DIV-GFX-108/110`。
> 红线：不改变可观察语义（像素/事件顺序/`SCRIPTPOS`/存档字节/翻译/诊断顺序）；不新增运行时开关、不新增 unsafe、不改游戏数据/样本；不做游戏特化；每批独立验证与可回退；未获主人明确指令不执行 git 写操作。

---

## 0. 本任务的核心与优先级

1. **核心 = 收尾 + 审计遗漏 + 继续简化**
   - 收尾：逐项消化 `v2-surface-direct-delete-task-book.md` 未勾选项、`V2-SURFACE-DIRECT-1`/`V2-VM-REDUNDANCY-*` 记录的“仍未完成/边界”项，以及 `PROGRESS.md` 中挂账的 Phase 0–5 P1/P2 残留。
   - 审计：对照官方模型与既有任务书，检查“说已简化但实际未删干净/仍有两套真值/仍有兼容包装/仍有死路径/仍有重复缓存或转换”的遗漏；产出可核对的清单，逐项决定 `删除/合并/共享/明确延后（附证据与理由）`。
   - 继续简化：优先删抽象层、桥接、双路径、双缓存、重复状态与重复代码，让路径更单一、更健壮，并顺带腾出 CPU/内存/解码预算。
2. **正确性永远第一**：所有收尾/简化必须对齐官方语义或有充分测试证据；与性能/简化冲突时取正确性；发现语义分歧先修正确性、写 DIV/PROGRESS，再恢复清理；无证据不猜，`Unimplemented` 只作过渡态并挂账。
3. **VM 是简化遗漏中的大收益项，但不是本任务另起炉灶做 Phase 5**：若审计确认 VM 仍有双执行路径（参考 handler/Plan）、双表达式求值器、双执行态/值存储、命令循环中遗留的重复步骤/查找/克隆/分配，这些属于“前序简化没做完”，应优先收口；指标用 `commands/frame`、每命令步数/成本、Slow 步数、快进 burst 记录清理收益，不为追数字改变调度/语义。
4. **其他模块是健壮性添头**：资产/文本/渲染/存档/声音/CLI 的重复缓存、容器、登记表、转换函数去重，主要价值是消除双份真值/漂移风险、保证项目健壮性并顺带减预算；排在正确性与未完成主项之后，低风险小步做，不投入大规模重写。
5. **禁止混批与无证据重构**：修正确性/对齐语义与性能/删冗余分提交；每批必须验证 goldens/哈希/测试；每项清理要能回答“删掉了什么/为什么安全/省了什么或修了什么风险”，否则不做。

---

## 0.1 AI 严格执行复选清单（每轮开工前先读；禁止跳读/偷懒）

> 本文件较长，后续 AI 必须按本清单逐条执行并在完成后勾选；未执行/未验证不得勾选，否则视为未完成。

- [x] 开工前已重新阅读本文件 §0/§0.1/§0.2、对应 §1.x 证据、§2 当前批次，以及 `AGENTS.md` 和相关 DIV；不凭记忆或旧上下文开工。（2026-12-23 审查收口轮已重读本文/审计/`DIV-GFX-108/109/110`/`DIV-RT-090`/`AGENTS.md`）
- [x] 本轮只处理 §0.2 中**一个编号项**（或主人明确指定的一组）；不顺手扩项、不混“正确性修复”与“性能/简化”提交。（主人明确指定一组：B/C 清理 + H-07/H-09/H-11/H-15 验证 + 审查发现的空标签文案 bug；本轮未执行任何 git 提交，同一未提交工作区收口）
- [x] 开工前先记录该项当前基线：命令、原始输出、文件路径（放 `target/tmp/pre-perf/` 或 PROGRESS），不凭感觉下结论。（基线见 `docs/tasks/v2-pre-perf-cleanup-audit.md` §3、`target/tmp/pre-perf/desktop/summary.txt`、`bench-eris.*`、`case-eris-symptom-enter-story.log`；本轮复测见 `target/tmp/pre-perf/review-*`）
- [x] 已核对官方语义/证据/现有测试；无证据时不猜、不写死游戏名/层名/格式特化；发现语义分歧先按正确性处理并建 DIV。（空标签文案对齐参考 `handlers/control.rs:743/796` 的 `标签不存在:(空标签)`；未新增游戏特化；语义边界遵从 `DIV-GFX-108/109/110` 与 `DIV-RT-090`）
- [ ] 改动前先有最小回归测试或微基准/诊断口径；明确不变量（像素/事件顺序/存档字节/`SCRIPTPOS`/翻译/诊断顺序不变）。**流程未达成**：B1/B2/B3/C 改动与空标签冒号修复在前，最小回归测试是审查后补齐（`plan_ir` 动态标签/复杂左值、`asset_weak`、`readback` 槽池单测+GPU、`text_compose` 配置单测、`patch_font_boot` 共享/重启）；不变量已由这些测试锁定，但此项按“改动前先写”的字面要求保持未勾。
- [x] 未新增 unsafe、未新增运行时开关（环境变量/配置双路径）、未改游戏数据/样本、未复制旧线代码。（`git diff` 核对：无新增 unsafe/env 开关；`host-android` 删除的 4 个死副本中 unsafe 随删除消失；未改 `cases/*.json`/游戏存档/样本）
- [x] 已完成代码/文档改动并运行 §3 必跑测试 + 真实样本 expected 哈希；缺样本/GPU 不可用按显式 SKIP 计数并写出，不空跑通过。（已运行并记录：`yu-rt`/`yu-engine`/`yu-gfx` 全绿；`yu-backend-wgpu` `v2_surfaces` 3 FAIL；`yu-save` 52 passed/3 ignored；`yu-format`/`yu-vfs` 全绿；`yu-sound` 默认全绿、设 `YURIS_SAMPLE_SDK0495` 时 2 个既有 gated OGG 用例 FAIL；`<project-eris>` case 9/9 FAIL、跨游戏 pre-cf119ae expected 4/4 FAIL（经 cf119ae 基线构建对拍确认 actual 与当前逐字节一致、非 B/C 新增漂移，主人豁免不更新）；`<game-a>` exe 缺失显式 SKIP；`<game-b>` 无预存 expected，用 cf119ae 对拍临时 `koto-start` case PASS；详见 PROGRESS `V2-PRE-PERF-REVIEW` 与 `target/tmp/pre-perf/review-*.log`。**门禁 RED，退出条件 2 未满足**）
- [x] 已记录优化前后同一 release 口径的指标（p50/p95/p99/max、相关分段/计数/内存），不拿旧基线冒充新结果。（前后同参数 release：`target/tmp/pre-perf/desktop/summary.txt` vs `target/tmp/pre-perf/review-desktop/summary.txt`；`bench-eris.*`/`case-eris-symptom-enter-story.log` vs `review-bench-eris.log`/`review-case-eris-symptom.log`；本轮背景负载更高：启动 GPU init、字体枚举与帧耗时整体偏慢，已在 PROGRESS 标注不据此宣称回归/加速，并保留原值）
- [x] 已更新 PROGRESS（成果与原始结果）、相关 DIV / 本文件复选列表；写清改了什么/删了什么/风险/回退。（见 PROGRESS 成果 `V2-PRE-PERF-BC` 与 `V2-PRE-PERF-REVIEW`、`docs/tasks/v2-pre-perf-cleanup-audit.md` §0/§5、`DIV-GFX-108` 尾部）
- [x] 未获主人当轮明确指令，未执行 git add/commit/push；完成后向主人汇报并等待确认再进入下一项。（本轮无任何 git 写操作）
- [x] 若任务未完成/被阻塞：对应复选框保持未勾选，写明阻塞原因、已尝试证据和下一步；严禁“先勾上再说”。（`H-09`/`H-11`/`H-15`/`H-21` 保持未勾并写明剩余 gate；`§8 #16` 保持未勾；门禁 RED 挂账）

## 0.2 性能优化候选执行复选列表（全部保持未勾选；按实测/优先级逐项推进）

> 编号用于批次引用；完成一项后勾选并写日期/提交号/证据/前后指标。未测前不得把候选当定论。

- [x] **H-01** 统一/缓存透明灰归一化：消除每次 `CG[FILE]` 对整图（koto PNG 约 17.85MB/张）扫描 + clone + 写入；解码时原地完成或按资产缓存，像素不变。（2026-12-23，未提交工作区：`TextureStore::decode_asset_cached` 解码后原地归一化，`insert_rgba`/`SurfaceStore::provide_asset` 注入路径同口径；`SurfaceStore::base_texture`/`resolve_source_arc` 去掉逐次扫描+clone，资产缓存/层表面共享同一 `Arc<Texture>`；新增 `decoded_asset_normalizes_transparent_gray_once_and_caches`，`asset_weak` 适配共享缓存生命周期；证据 `DIV-GFX-109` 尾部、`target/tmp/p5/{ab-base,ab-final-base,ab-final-new}/summary.txt`）
- [x] **H-02** 图片解码直写：YCG method 1 直接写最终缓冲（去 `decoded` 临时 Vec/`extend_from_slice`）、合并 BGRA→RGBA；评估 zlib 后端/并行。（2026-12-23，未提交工作区：YCG method 1 两段 zlib `read` 直接写入最终 `pixels` 偏移，消除每段临时 `Vec`+`extend_from_slice`；保留原错误/长度诊断与 `raw==0` 越位语义；BGRA→RGBA 评估后保留解压后单趟原地 `swap(0,2)`（避免再引入临时缓冲；zlib 单线程顺序解码未换后端）；回归 `yu-format` 112 lib + 真实 `<v479-x>` 60 帧 `rgba sha256`/shot PNG/display JSON 与基线逐字节一致）
- [x] **H-03** YDG + QOI：各瓦片直接写入最终画布 `y` 偏移，消除中间 `QoiImage`/`Texture` 分配与 `copy_from_slice`。（2026-12-23，未提交工作区：`yu_format::ydg::decode_qoi_into` 直接写调用方切片；YDG QOI 瓦片写最终画布 `y` 偏移，无中间 `QoiImage`/`Texture`+整片拷贝；WebP 瓦片保留宿主 `image` 路径留 H-04；回归 `qoi_into_matches_owned_decode`、`ydg_vertical_tiles_are_assembled_into_one_image` 与真实 `<v500-relirium>` `back_trial.ydg`(1920×1080 4×QOI) gated 用例通过；真实 `<v500-relirium>` 60 帧哈希与基线一致）
- [ ] **H-04** YDG WebP / 独立 WebP：实测 `image` 后端 vs 官方 libwebp 成本；必要时直写目标/换后端/并行解码（先对拍像素）。
- [ ] **H-05** 独立 QOI：测解码本身与归一化占比；先享 H-01/H-07，再按样本决定是否微优化。
- [ ] **H-06** JXL/AVIF（0.500 码 7/9）：保持显式未实现/不参与探测；等真实样本与官方证据后再接入，禁止空实现/mock 性能项。
- [x] **H-07** `TextureStore`/预取单实例：删除双 store 桥接（`insert_shared`/`cached_shared`/`provide_asset_arc` 跨 store）、双预取提交；保留缓存/预算/失败诊断语义。（2026-12-23，未提交工作区：会话/渲染器共享唯一 `Rc<RefCell<TextureStore>>`；`SurfaceStore.assets` 改弱引用投影 + 周期清理；回归 `yu-gfx/tests/asset_weak.rs`（预算回收/隐藏层/再 CG/CGACT 根合成/ONMOUSE/SAVE/LOAD/缺资产诊断）与 `surface_store::tests::weak_asset_refs_expire_and_prune_removes_dead_keys` 通过；桌面 WS/Private max 四场景均低于基线、字体枚举/资产解码同源，见 PROGRESS `V2-PRE-PERF-REVIEW`）
- [ ] **H-08** `CG[FILE]` 快进 burst 专项：按 A 基线抓 spike，拆分解码/转换/归一化/拷贝/上传；在不改命令时刻语义前提下评估场景预取。 **部分完成（2026-12-23，未提交工作区）**：实测 `<game-b>` 大立绘 1638×2987 PNG（约 1.06MB 压缩）解码 20.7ms（其中 zlib inflate 约 10.3ms、Paeth/Sub 反滤波约 9ms；`png` crate 自身 `next_frame` 与 `image` 同速），解码后 `normalize_transparent_alpha_zero` 改 64KB 块 rayon 并行（解码日志 1638×2987 首帧 8332→7744µs；归一化对 19.5MB 只扫一遍且逐像素独立）；池化零页分配评估见 H-10。同步解码（`CG[FILE]` 命令内 `ensure_asset_shared`）未改命令时刻语义；场景预取未启用（现有静态声明前瞻对运行期拼 key 的 `<game-b>` 无覆盖，动态预解码/延迟解析按语义风险高暂不做）。
- [ ] **H-09** `TextComposer`/`FontSource` 单实例：删/共享重复 composer，系统字体枚举一次，统一 glyph 统计；检查 `paint_layout`/`paint_draws` 每字分配。**实现完成、验收未完成**：共享唯一 `Rc<RefCell<TextComposer>>`、启动日志 `font_system_enumerations=1`、`FONTINFO`/glyph 统计/重启同源已补回归（`text_compose` 配置单测、`patch_font_boot::shared_text_composer_survives_restart_and_keeps_config`）；`paint_layout`/`paint_draws` 每字分配检查与优化留 Phase 5 专项，本轮不勾选。
- [ ] **H-10** CPU 图像动作热点实测与优化：`transition2_into` 当前单线程（对比 `transition_into_mut` 并行行）、TRANSITION/MERGE/MEIDO/ROTATION/TRIM（含 f64 路径与分配）。 **部分完成（2026-12-23，未提交工作区）**：`scale.rs`/`imageop.rs` 大图按行并行改用常驻 rayon 线程池（`Cargo.toml`/`Cargo.lock` 加 rayon 1.12；单次 8 线程 `std::thread::scope` 空任务实测 1.265ms），`transition2_into` 改并行行并整行拷贝 `copy_from/copy_to`，`row_span_rgba`/`alpha_span` 16 字节块快扫，`round_clamp_u8` 去 libm `f64::round`（测试捕获 0.49999999999999994 的 1 LSB 偏差后改精确余数比较），`scale_region_into`/`blend_transition_into`/`take_scratch_for_overwrite` 整块覆写去双写，`MERGE/MERGE2` 恒等走 `touch_image_pixels`（保留版本推进/文本链语义）；固定步长同场景慢日志 size2 2851→1436µs、transition 3751→2028µs、merge 1536µs→0（`target/tmp/p5/perf-batch2-fixed-final/`）。**同日追加**：`apply_merge_at_layers` 大图按行 rayon（逐字节对拍参考实现单测）、`fill_rect_paint_full`/`fill_rgba_pattern` 16 字节模式 rayon 分块填充、`filled_texture` 改 `vec![0u8; len]` 惰性零页 + 模式写、`take_scratch_for_overwrite` 优先复用“现有长度≥len”池缓冲(只 truncate，不 `resize(len,0)` 清零扩长)且池未命中直接 `vec![0u8; len]`(alloc_zeroed)、整层 `RECTPAINT/RECTPAINT3` 目标像素唯一时改 `rewrite_image_pixels_with_pool` 原地并行覆写；`<game-b>` 固定步长 2600 帧同场景 A/B：slow image 合计 422.9→296.8ms，rectpaint3 17 次 31.2ms→1 次 0.6ms（其余降到 500µs 日志阈值下），size2 132 次 134.8→86.6ms（avg 1021→656µs），transition 119 次 247.9→116 次 202.8ms（avg 2083→1748µs）；原始 `target/tmp/p5/imgpar-ab3/prev.{csv,err,jsonl}` 与 `target/tmp/p5/imgpar-final2/new.*`。零初始化新缓冲跳过跨度外清零的 `blend_transition_into_zeroed` 方案实测无收益（avg 1775→1817µs）未保留。MEIDO/ROTATION/TRIM 等 f64 滤镜路径未做，保持未勾。
- [ ] **H-11** `SurfaceStore` 内部开销：`history` 每次 apply 的 push/clone、`rewrite_pixels` COW/缓冲池、元数据 clone/retire、全图拷贝热点实测。（2026-12-23 已删除写-only `history`；其余留 Phase 5 实测） **部分完成（2026-12-23，未提交工作区）**：新增 `take_pooled`/`take_scratch_for_overwrite` 同长度零清零复用与 stale-buffer 回归；`MERGE/MERGE2` 恒等改 `touch_image_pixels` 不整图 COW 但保留版本/dirty/blank 语义；本轮同日追加：`take_scratch_for_overwrite` 改为仅复用长度≥需求的池缓冲（`truncate` 不补零）且未命中走 `vec![0u8; len]`，新增整层 `RECTPAINT3` 共享/唯一两路径 512×512 回归；其余 `rewrite_pixels` 元数据/retire/reclaim 固定成本仍待实测。
- [ ] **H-12** `GfxState::frame()` 投影成本：每帧全层排序/组 pass/`group_has_visible_content`/`sorted_children` 签名/ProbeCache 临时分配；评估增量/缓存复用，保持投影逐字段一致。
- [ ] **H-13** `CG`/`CGACT` 命令时刻解析开销：`params` SmallVec/`EngineValue::from_value`/槽名 Rc/`SurfaceBase` key clone/`cur_call_cmd`/`invalidate_frame` 每命令成本；面向 1 万命令/帧。 **部分完成（2026-12-23，未提交工作区）**：`path.rs::normalize/normalize_bytes/parent/child` 改 SmallVec 内联去每命令堆分配；`state.rs` `count_image_actions`/`first_image_action` 去两次 `BTreeSet` 分配，`apply_cgact` `paths` 改 `[Option<LayerId>;4]`，`note_emote_layer` 在无 `psb_probe` 时提前返回（不再每 CG 查层/克隆 key）；`params` SmallVec/`EngineValue::from_value`/槽名 Rc/`SurfaceBase` key clone/`cur_call_cmd`/`invalidate_frame` 仍待做，保持未勾。
- [ ] **H-14** `CGACT` 组/根前置重算成本（`cf119ae`）：`compose_group_current` 每次 `self.frame()` + 全量 `compose_frame` 包含根/所有组；验证是否为官方必需成本并考虑只算目标子树/复用投影。**部分完成**：已确认根/组前置重算为官方必需（`0x42c400→0x408b1d`，DIV-GFX-110 已归档），未删重算/未做目标子树缓存；剖析定位该命令尖峰主因是 `compose.rs` 亚像素 `Y=0.5` 原尺寸 Normal 立绘走通用 f64 逐像素路径（单次全屏约 45ms），已加 `draw_image_subpixel_normal`（k/256 定点 + 原 f64 回退 + 整数 Normal 混合，单测逐字节对拍）后快进一次性帧 `92.7ms→3.1ms`；其余组场景若出现新尖峰再做目标子树/缓存专项。
- [ ] **H-15** wgpu 渲染/呈现每帧临时结构：`present.rs` 的 HashMap/FxHashSet/BTreeMap/BTreeSet/Vec 每帧重建；三份 `ReadbackCache`/`snapshot_registry` 镜像/`TargetSet` 登记收敛；scratch 复用。（2026-12-23 已合并为 `ReadbackPool`（流式槽 + 最多 2 同步槽）并删除 `snapshot_registry` 死镜像，补单测 + GPU 隔离回归 `readback_pool_gpu_sync_and_stream_slots_are_isolated`；`present.rs` 每帧临时结构复用留 Phase 5，故保持未勾）
- [ ] **H-16** GPU 上传/版本 churn：层表面每次版本变化整图上传 vs 官方 tile/脏区更新；测立绘切换上传次数/字节并评估复用/分块。
- [ ] **H-17** 文本/快进 burst：`CGACT[TEXT]` 每字写表面、字体 fallback/面解析缓存、快进命令/文本绘制尖峰；先测后改。**部分完成**：逐命令剖析确认快进 `CGACT[TEXT]` 84.6/34.9ms 尖峰主因是 `FontSource::face_has_char` 每个新缺字逐 face `std::fs::read` 整份字体文件（微基准每个新汉字 5–11ms、全表 176ms）；现按 face 缓存 cmap 表字节（只读 cmap/校验 head+hhea+maxp，不常驻整份字体；首次探测 2.9ms、后续缺字 1–6µs），`ff-new2` 帧 1084/1090 tick 从 87.2/37.8ms 降到 1.9/2.8ms（work 2.2/3.1ms）；`CGACT` paint/COPY 固定开销与其余文本分配未做，保持未勾。
- [ ] **H-18** 存档/读档卡顿：`SAVE/LOAD` 表面像素复制/`image_block` BGRA↔RGBA 转换/PNG 编码、`GfxCapture` 拷贝；保持存档字节不变，非每帧但用户可感。
- [ ] **H-19** VFS/YPF 读取与候选探测：`read_source` 候选列表/exists 多次探测/Vec 分配、YPF entry 解压到中间 Vec、路径规范化/名称回退；测 I/O+解压占比。
- [ ] **H-20** 启动耗时：GPU init、`font_enum`（重复枚举）、boot tables、Plan IR 惰性编译尖峰、renderer/session 双初始化；只在正确性稳定后优化。
- [ ] **H-21** VM 残留简化项（对应 §2 批次 C）：剩余 Slow 站点/参考 vs Plan 表达式/双执行态与值存储；按每命令步数/成本记录收益，不做无官方证据的 skip 限速。**部分完成（剩余独立 gate）**：2026-12-23 已落地 LET 复杂左值/动态 GOSUB/GO FastOp 与共享表达式栈机，Slow 53239→51518；补 `plan_ir` 差分回归（复杂左值嵌套/多下标/复合赋值/错误顺序、动态标签空/缺失/非字符串/只求值一次/标签先于参数、空标签冒号文案）；SAVE/LOAD/FONT/SOUND/INFO/FILE/MATH 等 handler Slow 站点、`eval_window` 统一与双 pc/帧/值存储审计留后续独立 gate，保持未勾。

---

## 1. 已知待收尾清单（起点，实施前先复核）

> 说明：以下 §1.1/§1.3/§1.6 是任务制定时的**起点快照**（如“两套缓存仍存在”是审计前状态）；批次 A 审计表与批次 B/C 落地后的最新状态以 §0.2、`v2-pre-perf-cleanup-audit.md` §5 与 `PROGRESS.md` `V2-PRE-PERF-BC`/`V2-PRE-PERF-REVIEW` 为准。

### 1.1 任务书明确未勾选/部分完成项
- `TextureStore` 统一：渲染器与会话仍是两套缓存，用 `Arc<Texture>` 桥接（重复解码/预取/内存风险）。
- `TextComposer`/`FontSource`：会话与渲染器两套实例，系统字体枚举重复入口。
- 像素容器：`CapturedImage` 跨层 DTO 与 `Texture`/`PixelSurface` 仍待评估/收敛；`Surface`/`PixelSurface` 已是 `yu_gfx::Texture` 别名。
- wgpu：`RenderService`/`screen_surface`/`WgpuSnapshotSource` 已删，但三份 `ReadbackCache` 与 `TargetSet` 快照登记/`LayerSurfaces` 多套登记统计待合并。
- 编码/元数据：CP932 边界/隧道/YCG-YDG/`Codec`/`YscmTable` 二份已归位，但自动编码检测入口、`ParamTable` 共享实例等仍待审计。
- `yu-save` 图片块/像素转换、`yu-sound` 公共音频核心、host/CLI 重复 bench/case harness 未收敛。
- VM：参考 handler 与 Plan IR 语义实现大量已合并（IFBLEND/WORD/RETURNCODE/DomainCall(CG/CGACT/CGEND)/Info(CGINFO等)/VARACT/VARINFO/LOOPBREAK/END/WAIT），剩余 `LOAD/SAVE/FONT/SOUND/动态 GOSUB/GO/LET 复杂左值/STR 数组` 等 Slow 站点、参考表达式与 `ExprProgram` 两套求值器、`ExecState`/`TaskNode` 双 pc、`GosubFrame`/`V555Frame`、`VarStore`/任务寄存器等双存储待审计/收敛。
- P2 深层项未做：层节点直接持有/索引表面、渲染临时集合复用、旧统计/只读投影并入权威表等；只做评估，不默认实施。
- 移动端直出（Android/iOS internal screen texture）未切桌面直出 target，单列 deferred。
- `cf119ae` 引入的 `CGACT` 组/根前置重算属官方语义正确性成本，后续审计/基线需识别其开销，不得为性能改回错误语义。

### 1.2 需要专项审计的“路径简化遗漏”方向
- 全仓 grep/人工核对：残留兼容包装/旧字段/死代码/未调用分支/重复 DTO/重复元数据/重复缓存/重复排序或转换；任务书写“已删/已收口”但代码仍存在的残留。
- 单一真源核对：`SurfaceStore`/快照/目标/读回/层统计/资产缓存/字体缓存/命令表各自是否仍有多份镜像或代次。
- 双路径核对：会话 vs 渲染器、参考解释器 vs Plan、soft/tests-only 参考 vs 产品、自动编码检测两侧、bench 与 case harness。
- 每项结论进入清单：`已确认残留 / 需修改 / 明确保留(证据) / 延后(理由+owner)`，避免“看起来简化了实际没删干净”。

### 1.3 已确认的“实现路径过重”候选：图片解码与 `CG[FILE]`

> 说明：同一张图在官方和内核走的是不同实现，**文件字节相同不等于解码后到层表面的成本相同**。不同游戏/版本格式不同，不能一概而论：`<v479-x>` 的 `.png` 条目可能是 YCG 容器（如 279B `btn_plate_back_mask.png`），而 `<game-b>`（koto v494）的 `.png` 是**真实 PNG**（已解包 `cg/stand/1kot/1kot制服４影.png`：magic `89 50 4E 47`，IHDR 1332×3351 RGBA8，压缩 1,448,743B → 原始 RGBA 约 17.85MB）。以下区分格式记录，具体是否构成快进立绘掉帧主因需按批次 A 抓 `--asset-timing`/`--tick-split` spike 帧确认，但路径本身过重已经成立，列入待优化清单。

- 官方（0.495/0.479 `CG[FILE]`）：命令处理体内**同步**装载；0.495 `0x40c7c9` 按格式分派专用解码器：PNG `0x40fb54`（libpng 1.2.28）、BMP `0x40ff14`、JPEG `0x40f434`、GIF `0x40e2fc`、YCG `0x40dd44`（0.479 `FUN_004254e4`）、PSB `0x40e02c`。
  - 真实 PNG（koto）：libpng 解码到层 `+0x90` 目标缓冲；解码后 `0x40c748`/0.479 `0x428468` 对同一块 `+0x90` 原地做 alpha==0 → `0x00808080` 归一化；没有第二份 texture cache，也不做整图克隆。
  - YCG（v479 部分资产）：method 1 两段 zlib 直接解压到层 `+0x90` 目标缓冲偏移 `+0`/`+raw1`，method 0 直接 `memcpy` BGRA；0.495 在 `DAT_005b4814>=2` 时还有 worker 池任务 `0x3e9` 分支；同样原地归一化、直接 BGRA 无整图转换。
- 内核当前（`crates/yu-gfx/src/texture_store.rs` + `yu-format/src/ycg.rs` + `surface_store.rs`）的过重步骤：
  1. **共同路径（所有格式）**：`CG[FILE]` 缺 key 时 `TextureStore::ensure` 在命令内同步 `read_source → decode_asset → Arc<Texture>`；`SurfaceSession` 注入 `SurfaceStore.assets`；随后 `SurfaceStore::base_texture`/`resolve_source_arc` 每次对 `SurfaceBase::Asset` 调 `normalize_loaded_asset_alpha_zero`：**整图扫描 alpha==0 + 命中透明像素后整图 clone + 整图遍历写透明灰**，且归一化结果未缓存，**每次 `CG[FILE]` 建层/换图都会重复做**（即使 TextureStore 已命中同一资产）。以 koto 单张 1332×3351RGBA 立绘约 17.85MB 计，一次 `CG[FILE]` 额外产生约 17.85MB 分配 + ≥2 遍整图内存流量；快进一帧装多张立绘部件时按张数叠加。
  2. **PNG 路径（koto）**：`image::load_from_memory(bytes).map(|img| texture_from_rgba8(img.into_rgba8()))`：`image` 做了格式嗅探/解码/可能颜色转换；x86 上 `image` 解码本身未必慢于官方 libpng（此前同语料实测 1100×825 RGBA：`image` 约 1.9ms vs libpng 约 7.6ms），但官方解码后直接进目标 BGRA 表面并原地归一化，没有后续整图 clone；需实测确认我们的 PNG 解码 + `into_rgba8` 转换 + 归一化总耗时。
  3. **YCG 路径（v479）**：`ycg::decode` 两段 `flate2::read::ZlibDecoder` 各自解压到临时 `decoded: Vec<u8>`，再 `pixels.extend_from_slice(&decoded)` 拷进最终缓冲（整图额外分配+一次整图拷贝）；`flate2` 当前单线程顺序解两段；随后逐像素 `swap(0,2)` 把 BGRA 转 RGBA（整图遍历）；再叠加第 1 点的归一化扫描/clone/写入。
  4. `SurfaceSession` 与 `WgpuRenderer` 仍各有一套 `TextureStore`（`insert_shared`/`cached_shared` 桥接，快进首次装载后仍有双缓存条目/双预取入口）。
  5. 引擎 tick 末尾 `preloads` 共享桥接/`insert_shared` 额外查表；`prefetch` 默认关，开启时前瞻也只在 `frame % 60 == 0`，快进跳场景未必命中；默认所有首次 `CG[FILE]` 同步解码堆在命令所在 tick。
- 结论：
  - koto 真实 PNG 的过重项里，**已确认且量级最大的是每次 `CG[FILE]` 的整图归一化扫描+clone+写入（未缓存，约 17.85MB/张额外分配拷贝）以及双 store/双预取**；PNG 解码核本身是否慢于官方需实测，不能仅凭格式判定。
  - v479 YCG 额外再叠加临时缓冲/拷贝/BGRA 转换；不同格式分开测量。
- 待优化项（Phase 5/清理后专项，先测量再动手，保持像素/失败/诊断语义逐字节一致）：
  1. 透明灰归一化下移到解码写入阶段原地完成，或对每个资产缓存归一化结果一次，消除每次 `CG[FILE]` 的整图 clone/扫描；保持 ONMOUSE/COPY/图像动作读到的像素不变。
  2. YCG method 1 直接写入最终 `rgba` 缓冲（消除 `decoded` 临时 Vec + `extend_from_slice` 双拷贝），合并 BGRA→RGBA 转换；评估两段解压并行/更快 zlib 后端（需与官方语义/结果对拍）。
  3. `TextureStore` 单实例/单预取管线（见 B1 批次），避免双缓存与桥接路径。
  4. 快进场景专项测 `CG[FILE]` 同 tick 解码张数/耗时、PNG 解码 vs `into_rgba8` vs 归一化 clone 的细分时间与立绘 spike 占比；验证是否还需要在不改变命令时刻语义前提下做场景预取。
  5. 其他格式（PNG、BMP、YGD、WebP）同样记录单张解码/转换成本，按实测排序，不盲目替换后端（x86 上 `image` PNG 可能快于官方 libpng，勿凭格式名称下结论）。

### 1.4 0.500 新格式路径评估（YDG/QOI/WebP/JXL/AVIF）

> 0.500 扩展码表：`1=bmp 2=png 3=jpg 4=gif 5=ydg 6=webp 7=jxl 8=qoi 9=avif`（`DIV-GFX-093`）。是否过重按实现步骤与实测分别判定，不能按格式名一刀切。

- **YDG + QOI 瓦片（当前已实现，重点候选）**：
  - 官方 `FUN_00449a08` 解析容器后，把每片 QOI/WebP 解码进同一个 `width×总高` 缓冲的 `y` 偏移处；QOI 解码 `FUN_0044c670` 输出 BGRA，直接落到目标缓冲。
  - 内核 `decode_asset`（`texture_store.rs`）先分配最终 `rgba`，每片再单独 `decode_qoi` 生成一份 `QoiImage`/临时 `Texture`，校验尺寸后 `copy_from_slice` 拷进最终 `rgba`；每片多一次临时分配 + 整片拷贝（1920×1080 4 片示例 = 额外 4 次 1920×270 RGBA 分配与 ~8.3MB 拷贝），之后又叠加 `normalize_loaded_asset_alpha_zero` 的整图扫描/clone/写入。路径确实重。
  - 优化方向：QOI/YDG 解码器提供写入目标切片/行步长的入口，直接按帧高偏移写最终缓冲，消除中间 `QoiImage`/`Texture` 分配与 `copy_from_slice`；BGRA→RGBA 转换尽量合并进写入循环；保持瓦片纵向拼接语义与字节像素一致。
- **YDG WebP 瓦片 / 独立 WebP（当前用 `image` crate，需实测）**：
  - 0.500 编码码 2 的 WebP 瓦片与扩展码 6 的 `.webp` 都走 `image::load_from_memory` + `into_rgba8`，每片仍先产生中间图再拷贝拼回（同 YDG 额外拷贝）；v555 商业包 WebP 为主力格式。
  - 官方 0.500 走 libwebp（`YdgCodec::WebP` 注释已验证）；`image` 0.25 的 `webp` feature 后端（纯 Rust `image-webp` vs 平台 libwebp）速度未知，需用真实样本测 decode/转换/拷贝占比；若 WebP 单张明显慢，再评估换 libwebp/并行解码/直接写目标缓冲，不能凭“WebP 比 PNG 慢”印象直接改。
- **独立 QOI（扩展码 8，已实现）**：
  - 复用 `yu_format::ydg::decode_qoi`，本身无额外中间拼接拷贝，但仍有 `normalize_loaded_asset_alpha_zero` 整图 clone/扫描；先做归一化下移/缓存与统一 `TextureStore` 优化，再按样本测 QOI 解码本身是否需要优化（QOI 算法简单，通常非第一优先级）。
- **JXL（扩展码 7）/ AVIF（扩展码 9）**：
  - 当前 `ImageFormat::Jxl`/`Avif` 只做了扩展名/码表识别，**无解码器实现、无真实样本**（`DIV-GFX-093` 残余：码 7/9 不参与探测）；不属于“优化”范围，先保留显式未实现/探针，待真实样本与官方证据到位后再按“正确性优先”接入并基准测试，不能空实现/mock 性能项。
- **共同优化项（所有 0.500 格式受益，优先于单格式微优化）**：
  1. 归一化下移/缓存，消除每次 `CG[FILE]` 对 8–18MB 整图的扫描+clone+写入；
  2. `TextureStore` 单实例/单预取管线（见 B1），避免重复缓存与桥接；
  3. `CG[FILE]` 首次解码与快进 burst 实测后再定预取策略；按实测排序决定 QOI/YDG/WebP 哪个先做直接写入/并行/换解码后端。
- 验收：所有已实现格式（PNG/BMP/JPG/GIF/YCG/YDG-QOI/YDG-WebP/QOI/WebP）逐字节像素与现有 `yu-gfx`/`yu-engine`/`yu-format`/`yu-cli` 用例一致；新增微基准记录每种格式 `decode`/`conversion`/`normalization clone`/`copy` 分段耗时；缺样本格式显式 SKIP，不得空跑。

---

### 1.5 后续性能任务提示词（图片解码与 0.500 格式路径优化）

> 以下为后续交给 AI 执行时的提示词草案（尚未执行；先保持正确性与测量，按证据落地）。

```text
你是 yuris-kernel (v2) 的性能与图形实现工程师。任务：优化 CG[FILE] 图片解码与 0.500 新格式（YDG/QOI/WebP）路径，为立绘/快进场景消除单帧解码尖峰，同时严格保持官方语义与像素逐字节一致。

【先读】
- AGENTS.md、docs/divergences/DIV-GFX-108/109/110、DIV-GFX-093
- docs/tasks/v2-pre-perf-cleanup-task-book.md §1.3/§1.4（本任务背景与已确认的额外步骤）
- crates/yu-gfx/src/texture_store.rs (`decode_asset`/`load_inner`/`resolve_shared`/`read_source`)
- crates/yu-format/src/ycg.rs、crates/yu-format/src/ydg.rs
- crates/yu-gfx/src/surface_store.rs (`base_texture`/`resolve_source_arc`/`normalize_loaded_asset_alpha_zero`)
- crates/yu-engine/src/engine.rs tick 的 preloads/shared_preloads/preload 分支

【任务】
1. 先建基线并取证（不改产品语义）：
   - 用 release 桌面 `run --mode desktop` + `--asset-timing=on --tick-split --frame-stats --spike-log`（或临时诊断计数）复现立绘/快进掉帧帧；
   - 输出 spike 帧拆分：`CG[FILE]` 同 tick 张数、每张 key/格式/尺寸/压缩字节、`decode_us`、`into_rgba8`/转换耗时、`normalize_loaded_asset_alpha_zero` 扫描/clone 耗时、TextureStore 是否重复解码、GPU 上传耗时；
   - 记录 koto(v494 PNG) 与 v500/v555 素材（YDG QOI/WebP、WebP）分别的基准；缺真实样本的格式显式 SKIP，不假造。
2. 按实测优先级实现以下优化候选（每项可独立提交/回退，保持官方语义）：
   a. 透明灰归一化：不改变像素结果，改为解码写入时原地完成或按资产缓存一次归一化结果；消除每次 `CG[FILE]` 的整图扫描 + clone + 二次遍历（当前 1332×3351 RGBA 约 17.85MB/次）。
   b. PNG/YCG/YDG-QOI 等解码路径：避免临时大缓冲/整图二次拷贝（YCG method 1 直接写最终缓冲偏移，YDG QOI 每片直接写最终画布 y 偏移，消除中间 Texture + copy_from_slice）；合并必要的 BGRA/RGBA 转换。
   c. 500 格式：YDG WebP/独立 WebP 先测 `image` 后端成本；若确实过重，再评估直接写目标缓冲/更快 libwebp/并行解码（需先确认官方格式结果与像素逐字节一致）；JXL/AVIF 无实现无样本时只保留显式未实现，不空实现。
   d. 单一 TextureStore/单预取管线（如该前置尚未完成）：删除双缓存桥接、双预取提交；预取只在不改变命令时刻语义/缺资产诊断时机/像素结果的前提下启用或按场景优化。
   e. 避免 `CG[FILE]` 重复归一化/重复解码（同一 key 只做一次工作），保留 LRU/预算/失败缓存语义。
3. 每一步必须：
   - 先写回归/微基准测试（含 1332×3351 级 RGBA PNG、1920×1080 YDG QOI、WebP 瓦片、YCG method1、透明像素/全透明/无透明边界）；
   - 跑 `cargo test -p yu-format -p yu-gfx -p yu-engine --tests --locked --offline`，以及真实样本 case expected 哈希（`<game-b>`/`<v479-x>`/`<v500-relirium>`/`<v555-1>` 等）逐字节一致；
   - 记录优化前后同一 release 基线的 decode/转换/归一化/总 tick p95/p99/max 与内存数据；不得改像素/事件/存档/SCRIPTPOS/翻译/诊断顺序；
   - 未获主人明确指令不执行 git 写操作；不新增 unsafe/运行时开关/游戏特化；发现语义分歧先修正确性并写 DIV。
4. 输出：改动摘要、证据锚点/官方地址、前后数据、回归命令结果、剩余风险与下一步。
```

---

### 1.6 其他疑似过重路径普查（待实测排序，全部对应 §0.2 编号）

> 说明：以下为代码审阅/已有数据发现的候选，**除标注已确认外均需用批次 A 基线实测定性/定量**；不要凭代码印象直接改，也不要把候选当结论。每项测量统一用 release、同场景、`--tick-split/--asset-timing/--frame-stats/--spike-log`（或已有 perf 字段），指标放 `target/tmp/pre-perf/`。

1. **H-10 CPU 图像动作（立绘/转场/合层）** — 部分已确认实现差异，需实测占比。
   - `imageop.rs::transition2_into` 目前是单线程 `for ty in y_start..y_end`；同文件 `transition_into_mut` 已用 `parallel_rows_range` 并行行；`TRANSITION2` 全屏遮罩过渡可能是转场/立绘特效尖峰，需对比并行化收益。
   - `imageop.rs` 的 `transition_into_mut`/`MERGE`/`MEIDO` 等已部分行并行，但仍有逐像素 `[u8;4]` 拷贝/函数调用；`imagefilters.rs` 的旋转/马赛克/模糊等含 f64 三角函数/`sqrt`（`ROTATION` 等）需实测是否热门。
   - `TRIM`/alpha 包围盒扫描、`SIZE/SIZE2` 重采样、`RECTPAINT*` 全图填充、`REVERSE/H/V` 等按实际触发频度排；`SurfaceStore::image` 的 `source_arc`/`target_old_or_source` 可能触发整图 COW/拷贝。
   - 测法：per-action 计数/耗时（`surface_store` perf 的 `image` 分段/`slow image action` 日志/临时计时），抓立绘切换帧 top action。
2. **H-11 `SurfaceStore` 内部固定开销** — 需实测，面向命令密集帧。
   - `SurfaceStore::replace` 每次表面变更 push `history.push((layer.clone(), version, "apply"))`（上限 65536，`LayerId` clone/字符串），若 `history` 仅诊断/测试使用，考虑按需开启/减少分配；不能删测试依赖。
   - `rewrite_pixels` 的 COW/scratch pool、`SurfaceMeta` 克隆（含 `file`/`source_chain` Vec）、`retire`/`reclaim`、`dirty_layers` 插入、每命令 `record_apply`；`base_texture` 归一化克隆（H-01）也在此路径上。
   - 测法：`--perf-probe` 的 `apply_calls/apply_us`、`install/retire/new_tex` 字节、分配 profile；10k 命令/帧场景看固定开销占比。
3. **H-12 帧投影/层树遍历（每 tick `GfxState::frame()`）** — 重点候选，需实测 `gfx_frame_us`/`build_us`。
   - `frame()` 在每次 `on_domain` 后失效，每 tick 重建 `CompositorFrame`：遍历/排序全部 `nodes`（`f.layers.sort_unstable_by`）、`build_group_passes` 全树 DFS + 每父组 `sorted_children` 重算签名/缓存、`group_has_visible_content` 子层扫描、`emit_children_ops`/`emit_image_subtree`；500–1000+ 层/282 组场景固定成本可能达毫秒级。
   - 现 `frame_cache` 被每条命令 `invalidate_frame` 清掉，命令多时每 tick 必须重投影一次；需要评估“只让受影响结构标脏/复用组 pass/避免每帧全排序”的增量方案，但必须保持 `frame.layers`/`passes` 输出逐字段一致。
   - 测法：现有 `--tick-split` `gfx`/`build` 段、`frame_cost` 结构测试扩展计时（人工量化）、record-events-off 对比。
4. **H-13 `CG`/`CGACT` 命令时刻解析固定成本** — 需实测（命令数乘数）。
   - `apply_cg_inner`/`apply_cgact` 每命令构造 `SmallVec<[(Rc<str>, EngineValue, bool); 8]>`，对非 ID/动作参数做 `EngineValue::from_value`（字符串值会 clone），`cg_names.get(...).cloned()` 克隆 `Rc`，`cur_call_cmd.clear()+push_str`，`surface_resolve_base` 再克隆 `key`；每命令 `on_domain` 还 `invalidate_frame`（RefCell take）。
   - 虽 VM `DomainCall` 已 FastOp，Gfx 消费端仍逐命令分配；面向 1 万命令/帧可能显著。优化须保持参数槽名/类型诊断/命令序完全一致。
   - 测法：`CG/CGACT` 命中数 × `ns/command`（V2-VM-REDUNDANCY-4 已测约 0.7–0.8µs/条），批量/字符串参数场景单独拆；`gfx_census`/临时 profiler。
5. **H-14 `CGACT` 组/根前置重算（`cf119ae` 新成本）** — 架构上已确认每次整帧合成，需实测触发频度。
   - `compose_cgact_group_if_needed` 每次 `ID` 为组（尤其 `:/W0/` 截屏/存档/UI）都 `self.frame()` 重建投影 + `compose_group_current` 调 `compose_frame`（根目标重算根+全部组，子组目标也先算全帧再只装子树）；官方 `0x408b1d(group)` 只递归目标子树，但我们的 `compose_frame` 全量算。
   - 候选：只合成目标组子树（`compose_group` 需支持嵌套子树）、复用投影/避免重复全量组 pass；保留 `CGACT` 动作前必须重算的语义（不能为快回退到错误读旧 root）。
   - 测法：`--perf-probe` 的 `materialize_calls/us` 与 `surface` 诊断、存档/截图帧 spike 对比。
6. **H-15 wgpu 呈现/读回/目标登记** — 新代码审阅发现每帧临时结构，需实测 `render_ms`（正常 1.0–1.2ms 仍有预算）。
   - `present.rs::plan_surfaces` 每帧新建 `live_ids: FxHashSet`、`referenced_ids`、`layer_index: HashMap`、`live_upload_ids`、`vertices: Vec`、`planned_passes: Vec`、`transition_bind_groups: Vec`、`transition_buffers`、`bases: BTreeMap`、`live_offscreen: BTreeSet` 等；层多时分配/哈希成本累积。
   - `WgpuRenderer` 三份 `ReadbackCache`（`readback`/`scale_readback`/`snapshot_readback`）、`snapshot_registry: BTreeMap` 与 `TargetSet` 镜像、`TargetSet` 的 `BTreeMap` offscreen/composites、`passes.rs` 每帧 skipped/failed/target 集合；与 B/D 批重复登记合并。
   - 测法：`render timing`（plan/encode/draw）、分配计数/临时集合大小；headless/direct/desktop 分开。
7. **H-16 GPU 表面上传/版本 churn** — 需实测 `upload_bytes/帧`、立绘切换帧上传次数。
   - 立绘/SURFACE 每次图像动作产生新 `SurfaceVersionId`，`present.rs` 按版本变化上传整张纹理（1332×3351 RGBA 约 17.85MB/张）；官方 `0x40af1c` 从 `+0x90` 上传分块 tile 纹理，是否只更新用到的 tile/避免整图每帧重传待证据。
   - 候选：脏区/分块上传、版本复用/避免无变化重传、复用缓冲；必须保持像素与呈现结果一致，改动需 GPU 对拍；先测上传字节占比再决定是否值得。
8. **H-09 文本/字体** — 已确认双实例/重复枚举；文本绘制分配需测。
   - 会话/渲染器两套 `TextComposer`/`FontSource`；`Engine::new` 调 `renderer.font_families()`（当前 `font_enum` 约 132ms）再给会话配置另一套 `TextComposer`；`TextComposer::paint_layout` 每次构造 `prepared`/`style_cache` Vec 并 clone `font_name`/style；`faces`/`ascent_cache`/`decode_cache` 分开两套。
   - 快进文本 burst 时 `CGACT[TEXT]` 每字进入 `paint_text`/`rewrite_pixels`；测 paint_us/glyph 数与单字分配。
   - 优化方向：单实例、一次枚举、缓存 layout/style（键覆盖全部像素影响字段）、避免每字 clone；保持文本/翻译/诊断一致。
9. **H-17 文本/快进脚本 burst** — 已记录线索（旧真机 `tick=94.6ms`, `ops=970996` 一次泵入近百万命令；当前 VM FastOp 已大幅改善，但需新基线）。
   - 跳过文本时脚本循环推进大量 `CG/CGACT/LOAD/WORD/TEXT`，同时首用资产同步解码、文本写面、帧投影重建都在同 tick；不预设给 VM 限速/时间片（须先证官方 skip 节奏与让出语义）。
   - 测法：快进场景每 tick `commands_pumped`、`commands/frame` 分布、spike 帧 top 命令、解码/文本/surface/投影拆分；按实测决定优化方向。
10. **H-18 存档/读档/缩略图（非每帧但用户可感）**：
    - `SAVE[ID]` 表面像素复制 + `yu-save::image_block` 的 BGRA/RGBA 转换/PNG 编码；`LOAD[ID]` 反序列化+像素复制；`GfxCapture::capture` 复制整张像素并可能走转换；`GfxSave`/缩略图路径与普通每帧路径共用 `Texture` 但存在往返拷贝。
    - `cf119ae` 的 `CGACT` 组截屏与 `SAVE` 同帧时还会触发 H-14 全量合成；测存档确认/保存帧的 spike 拆分；优化方向为共享像素转换 helper、减少拷贝/分配、保持存档字节布局（A=1680/+0x88、DNO3 通道序、压缩字节）逐字节不变。
11. **H-19 VFS/YPF 读取与候选探测**：
    - `TextureStore::read_source` 每次 miss 构造候选列表并多次 `source.exists`，再 `source.open`；`yu-vfs/src/ypf.rs` 的 `open` 读 entry 到 Vec 并可能 zlib 解压（`ypf.rs:1927` `read_to_end`）；散盘/多 pack 叠加时 `mount` 逐源探测；`name_encoding_fallback` 会 `list` 整目录。
    - 测法：`asset_timing` 把 IO/解压 vs 图像解码分开计时（临时 probe/已有 `load` 计时）；大包冷启动/快进场景统计候选探测次数/失败回退次数；优化方向：单候选快路径、缓存目录索引/entry offset、避免重复解压/拷贝（需保持多 pack 叠加/编码回退/诊断口径）。
12. **H-20 启动耗时（用户可感，非每帧）**：
    - R0 数据：`Engine::new` ~956ms = GPU init ~694ms + 字体枚举 ~132ms + boot tables ~75ms；`renderer.font_families()` 无条件枚举；Plan IR 惰性编译在脚本首用/快进时可产生尖峰；session/renderer 各自初始化 `TextureStore`/`TextComposer`/字体。
    - 优化方向：H-07/H-09 单实例、字体枚举延迟/共享、boot 表加载并行/裁剪（先测）、Plan 预编译按需/后台（不改变脚本时序）；不要动 GPU 初始化语义前先测分段。
13. **H-21 VM 残留简化项**：见 §1.1 与 §2 批次 C；保留作为最大“每命令乘数”候选，但本任务核心是清理前序未完成简化，不另起 Phase 5 微优化。

---

## 2. 分批计划（按优先级排序）

### 批次 0（贯穿）：正确性门禁

- 任何批开工前核对该批触及路径的官方证据/开放 DIV；无证据不动语义。
- 每批必须通过相关单测 + 真实样本 expected 哈希逐字节一致 + `cargo build --workspace --all-targets`；发现语义漂移先修正确性。
- 每批只做一件事，修正确性与清理/简化分开验证、分开提交（经主人确认）。

### 批次 A：未完成清单核对 + 全仓遗漏审计（先产出清单，不改行为）

- A1 逐项复核 §1.1 与 `v2-surface-direct-delete-task-book.md` §8 勾选状态，对照当前代码标注：`已完成/部分完成/未开始/已失效`，纠正过时文档。
- A2 专项扫描 §1.2：
  - 生产路径是否仍有双缓存/双实例/桥接（`TextureStore`、`TextComposer`、`FontSource`、`ReadbackCache`、快照登记、`LayerSurfaces`）；
  - 旧命令/兼容 DTO/字段/死分支/仅测试兼容包装是否残留；
  - 重复像素转换/编码检测/命令元数据/排序缓存/投影缓存；
  - VM 参考/Plan 双实现、双执行态/帧/值存储、剩余 Slow 站点清单；
  - 外围 `yu-save`/`yu-sound`/host-CLI harness 重复。
- 产出：`docs/tasks/...` 附录或独立审计表（路径/文件/证据/判定/风险/建议批次），并给出清理后预期收益类别（正确性/健壮性/内存/解码/每命令成本），不夸大。
- A3 轻量测量基线（服务于清理前后确认，不做 Phase 5 调优）：
  - 记录正常游玩、快进、CG 密集、存档/读档四类 release 桌面指标；
  - VM 指标：`commands/frame`、`fast/slow/ref` 步数、每命令成本、热点、尾延迟；
  - 其他：资产 resolve/misses/解码、`surface apply`、`text_paint`/glyph cache、`readback_bytes`、RSS/Private、启动 `font_enum`；
  - 产物放 `target/tmp/pre-perf/`，临时 case 不入库。
- 退出：审计清单经主人确认优先级；基线可复跑；不改产品行为/golden。

### 批次 B：单一真源/缓存与资产文本收敛（健壮性 + 预算卫生）

按 A 的结论逐项做，低风险先做；生产路径单实例、删除旧桥接/镜像。

- **B1 `TextureStore`/预取单实例**：
  - 生产引擎只保留一份权威 `TextureStore`/解码/预取，会话与渲染器共享；删除 `insert_shared`/`cached_shared`/`provide_asset_arc` 跨 store 桥接、`shared_preloads`、双 `prefetch_assets` 提交；统一 miss sweep/`asset_timing`。
  - 保留 `generation`/evicted keys 的 GPU 增量上传语义、缺资产诊断时机；同 key `CG[FILE]` 不二次解码。
- **B2 `TextComposer`/`FontSource` 单实例**：
  - 审计渲染器是否实际消费自己的 composer/font；无用则删，有用则共享同一实例；系统字体枚举/加载只做一次并注入 `FONTINFO`；保持 `FONT`/`FONTINFO`/`--font`/`--font-lock`/`patch_font` 语义与 glyph 统计单一来源。
- **B3 wgpu 读回/快照/目标登记收敛**：
  - 三份 `ReadbackCache` 合并为一份可复用池；`snapshot_registry` 与 `TargetSet`/`LayerSurfaces` 登记统计去镜像；保持 `readback_bytes=0`、`--shot`/SAVE/LOAD/缩放/外部纹理正确与快照生命周期。
- **B4 像素/元数据/外围按审计结果小步**：
  - `CapturedImage`/`yu-save::image_block` 转换统一，存档布局/压缩字节逐字节不变；
  - 自动编码检测单一入口（`yu-format::codec::auto::detect` 与 `yu-vfs::encoding::detect` 一侧薄委托），保持 Decision/候选顺序/导出与补丁结果；
  - `ParamTable`/`YscmTable`/投影缓存只做证据明确的安全共享；
  - `yu-save`/`yu-sound`/host-CLI harness 仅低风险收敛，不阻塞前面。
- 验收：生产代码单实例 grep 守卫；相关 crate 全测试；跨游戏 case/像素/存档/翻译/`SCRIPTPOS` 哈希逐字节一致；前后指标/健壮性风险变化入 PROGRESS。

### 批次 C：VM/表达式简化残留收口（属于未完成简化，按审计清单推进）

- 先按 A 审计确认哪些是“简化没做完的残留”（而非新增算法优化）：
  - Plan 批处理循环与 Slow 切换中仍存在的重复取指/查找/分配/包装/多余状态检查；每命令少一步的收益可量化记录，但以删除冗余、保持语义对齐为前提。
  - 剩余 Slow 站点按实际频次/复杂度逐步并入 FastOp 或共享执行体；参考 handler/FastOp 共用一份语义 helper，禁止双份漂移；保持 `--plan-ir=off` oracle 与差分测试。
  - 参考 `eval_window` 与 Plan `ExprProgram` 去重/统一，消除两套算术/比较/类型转换语义。
  - `ExecState`/`TaskNode` 双 `script_id/pc`、`GosubFrame`/`V555Frame`、`VarStore`/任务寄存器等双存储收敛；保持 `SCRIPTPOS` 线格式、存档变量、v555/旧版帧语义。
  - 快进命令 burst 只做审计定位与清理收益记录；**不设 VM 时间片/限速/调度改动**（需官方证据另立任务）。
- 验收：`yu-rt` 全测试（plan_ir 差分/fixture/corpus）、`--plan-ir=off` 对拍、真实样本哈希一致；若某项改动大/风险高，拆出独立 gate，不阻塞 B 批和小步清理。

### 批次 D：深层结构评估门（不默认实施）

- 基于审计+B/C 后数据再评估：层节点直接持有表面、渲染每帧临时集合 scratch 复用、只读统计并入权威表、移动端直出等。
- 每项先给证据与收益（正确性/健壮性/内存/每命令成本），收益不足或风险过大只记录不实施，留作后续 Phase 5 输入。

---

## 3. 每批固定验收与记录

```text
cargo check --workspace --all-targets --locked --offline
cargo test -p <受影响 crate> --all-targets --locked --offline --no-fail-fast
cargo test -p yu-rt --tests --locked --offline（涉及 VM 时）
cargo test -p yu-engine --tests --locked --offline
cargo test -p yu-gfx --tests --locked --offline
cargo test -p yu-backend-wgpu --tests --locked --offline
cargo build --workspace --all-targets --locked --offline
release 样本 case：<game-a>/<project-eris>/<v555-1>/<v479-x>/<v479-kuro>/<game-b>
  expected png_sha256 / display_json_sha256 / save_state_sha256 逐字节一致
桌面 release frame-stats：正常游玩 + 快进 + CG 密集 + 存档/读档
  辅助记录：commands/frame、fast/slow/ref steps、资产 resolve/misses、surface apply、
  text paint、readback_bytes、RSS/Private、font_enum
```

- 缺样本/GPU 不可用显式 SKIP 并计数，禁止空跑通过。
- 每批汇报：对应任务书未勾选项/审计项编号、证据锚点、改了什么/删了什么、前后指标、风险/回退、下一步；经主人确认再继续或提交。

## 4. 退出条件（本任务收尾门槛）

1. **清单收干**：`v2-surface-direct-delete-task-book.md` §8 与本任务书 §1.1 每项都有结论（完成/明确延后+证据+理由），无“文档写已删但代码还在”的残余；遗漏审计表关闭。
2. **正确性零回归**：触及路径对齐官方语义；全部单测、golden、跨游戏样本、存档/翻译/`SCRIPTPOS` 哈希逐字节一致；`Unimplemented` 仅过渡态并挂账。
3. **简化落地**：B/C 确认的单实例/单一真源/重复路径清理完成，旧桥接/镜像/死字段按审计决定删除或明确保留；生产路径更单一，健壮性风险下降。
4. **预算记录**：四类场景前后基线对比记录（尤其 VM 每命令成本/快进 burst 与资产/表面/文本/内存变化）；把剩余真正性能瓶颈与候选按 `VM 命令 vs 资产解码 vs surface apply vs 图像动作 vs 文本 vs 呈现` 排序，作为 Phase 5 输入。
5. **不越界**：本任务不做 Phase 5 算法/线程池/GPU timestamp/跳过调度优化；深层重构/移动端直出无实测或单独授权不启动。
