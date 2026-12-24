//! `yu-cli` 入口:run / serve / dev / case / bench。
//!
//! help 三态:总览(`help`/`-h`/`--help`)、逐命令(`help <command>`)、
//! 就地(`yu-cli run --help`)。

use yu_cli::build_info;
use yu_cli::{output, CliResult, Failure, EXIT_FAIL};

// 全局分配器(默认 feature `mimalloc`;`--no-default-features --features desktop`
// 可关)。只影响本进程的 Rust 分配,不改变任何引擎语义。
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // 统一控制台(Q1):启动时刻戳先行,日志行才有 `[  +s]` 前缀。
    yu_log::console::init_process_start();
    // log 门面桥(P4 M-E):先于任何引擎/依赖初始化;级别见 YU_LOG。
    // `--log-level X` 是全局参数,先摘出来再交给子命令(子命令不认它);
    // `--color on|off|auto` 同为全局参数(auto 时按 NO_COLOR/CLICOLOR_FORCE/
    // stderr 终端检测解析)。
    let mut tokens: Vec<String> = std::env::args().skip(1).collect();
    match extract_globals(&mut tokens) {
        Ok(()) => {}
        Err(message) => {
            output::error(format!("[yu-cli] {message}"));
            std::process::exit(EXIT_FAIL);
        }
    }
    // `run --mode desktop` 由桌面模式自建 log 门面与共享 JSONL 写者:门面在
    // init 时接管桌面模式打开的文件(与内核 Diag 同一个 `JsonlFile`,
    // Q1 R4 单写者契约)。其余路径在此统一接管。
    if !desktop_run(&tokens) {
        yu_log::facade::init(std::sync::Arc::new(yu_log::console::facade_line_to_stderr));
    }
    let code = match dispatch(tokens) {
        Ok(()) => 0,
        Err(failure) => {
            output::error(format!("[yu-cli] {}", failure.message));
            failure.exit
        }
    };
    // 日志写者异步(桌面宿主已在 `finish` 里刷过;这里兜底门面 JSONL 与
    // 控制台缓冲,`process::exit` 不跑析构)。
    log::logger().flush();
    std::process::exit(code);
}

/// 从参数里摘出全局旗标(任意位置可用;子命令不认识它们):
/// `--log-level quiet|error|warn|info|debug|trace|verbose` → `YU_LOG`,
/// `--color on|off|auto` → 控制台颜色覆盖。
fn extract_globals(tokens: &mut Vec<String>) -> Result<(), String> {
    let mut log_level: Option<String> = None;
    let mut color: Option<bool> = None;
    let mut i = 0;
    while i < tokens.len() {
        let (name, value, consumed_next) = if tokens[i] == "--log-level" || tokens[i] == "--color" {
            let name = tokens[i].trim_start_matches('-').to_string();
            if i + 1 >= tokens.len() {
                return Err(format!("--{name} 需要一个值"));
            }
            (name, tokens[i + 1].clone(), true)
        } else if let Some(rest) = tokens[i].strip_prefix("--log-level=") {
            ("log-level".to_string(), rest.to_string(), false)
        } else if let Some(rest) = tokens[i].strip_prefix("--color=") {
            ("color".to_string(), rest.to_string(), false)
        } else {
            i += 1;
            continue;
        };
        tokens.drain(i..=i + if consumed_next { 1 } else { 0 });
        match name.as_str() {
            "log-level" => log_level = Some(value),
            _ => match value.trim().to_ascii_lowercase().as_str() {
                "on" | "always" => color = Some(true),
                "off" | "never" => color = Some(false),
                "auto" => color = None,
                other => {
                    return Err(format!(
                        "--color 只接受 on|off|auto,收到 `{other}`"
                    ))
                }
            },
        }
    }
    if let Some(level) = log_level {
        // 取值解析只有 `yu_log::LogLevel` 一份(与内核门槛/门面桥同一份)。
        // `verbose` = 最低档,额外显示 `Severity::Verbose`(幂等空操作等
        // 「正常但值得留痕」的事实);其余档位都不显示该级别。
        let level = yu_log::LogLevel::parse(&level)
            .map_err(|error| format!("--log-level: {error}"))?;
        std::env::set_var("YU_LOG", level.as_str());
    }
    if let Some(on) = color {
        yu_log::console::set_color_override(on);
    }
    Ok(())
}

/// 命令行是否为 `run --mode desktop`(桌面模式自己接管 log 门面)。
fn desktop_run(tokens: &[String]) -> bool {
    if tokens.first().map(String::as_str) != Some("run") {
        return false;
    }
    let mut i = 1;
    while i < tokens.len() {
        if tokens[i] == "--mode" {
            return tokens.get(i + 1).map(|value| value == "desktop").unwrap_or(false);
        }
        if let Some(rest) = tokens[i].strip_prefix("--mode=") {
            return rest == "desktop";
        }
        i += 1;
    }
    false
}

fn dispatch(tokens: Vec<String>) -> CliResult<()> {
    let Some(command) = tokens.first().cloned() else {
        output::raw(OVERVIEW);
        return Ok(());
    };
    let rest = tokens[1..].to_vec();

    if matches!(command.as_str(), "help" | "-h" | "--help") {
        match rest.first().map(String::as_str) {
            None | Some("help") => output::raw(OVERVIEW),
            Some(cmd) => print_command_help(cmd)?,
        }
        return Ok(());
    }
    // 就地 help:已知命令后跟 `--help` 时只打印用法,不进入参数解析。
    if rest.iter().any(|token| token == "--help") && is_known_command(&command) {
        print_command_help(&command)?;
        return Ok(());
    }

    match command.as_str() {
        "run" => yu_cli::run::from_args(rest),
        "serve" => yu_cli::server::run(yu_cli::server::ServeOptions::from_args(rest)?),
        "dev" => yu_cli::dev::from_args(rest),
        "case" => yu_cli::case::from_args(rest),
        "bench" => yu_cli::bench::from_args(rest),
        "export" => yu_cli::export::from_args(rest),
        "pack-translation" => yu_cli::pack_translation::from_args(rest),
        "unpack" => yu_cli::unpack::from_args(rest),
        "version" | "-V" | "--version" => {
            output::line(format!(
                "yu-cli {} (marker {})",
                env!("CARGO_PKG_VERSION"),
                build_info::ENGINE_MARKER
            ));
            Ok(())
        }
        other => Err(Failure::new(
            EXIT_FAIL,
            format!(
                "未知子命令 `{other}`;可用: run | serve | dev | case | bench | export | pack-translation | unpack | help \
                 (逐命令细节: yu-cli help run)"
            ),
        )),
    }
}

fn is_known_command(command: &str) -> bool {
    matches!(
        command,
        "run" | "serve" | "dev" | "case" | "bench" | "export" | "pack-translation" | "unpack"
    )
}

fn print_command_help(command: &str) -> CliResult<()> {
    let text = match command {
        "run" => RUN_HELP,
        "serve" => SERVE_HELP,
        "dev" => DEV_HELP,
        "case" => CASE_HELP,
        "bench" => BENCH_HELP,
        "export" => EXPORT_HELP,
        "pack-translation" => PACK_TRANSLATION_HELP,
        "unpack" => UNPACK_HELP,
        other => {
            return Err(Failure::new(
                EXIT_FAIL,
                format!(
                    "`{other}` 没有单独的 help;可用: run | serve | dev | case | bench | export | pack-translation | unpack"
                ),
            ))
        }
    };
    output::raw(text);
    // 运行参数段与 `HostTuning::from_args` 共用同一批旗标(所有跑引擎的
    // 子命令都接受;dev 只透传给 yu-serve)。
    if is_known_command(command) && !matches!(command, "export" | "pack-translation" | "unpack") {
        output::raw(yu_cli::args::HOST_TUNING_HELP);
    }
    Ok(())
}

const OVERVIEW: &str = "\
yu-cli · 桌面唯一入口(headless + --mode desktop)+ 本地服务 + 用例执行器

用法:
  yu-cli <command> [args...]     # 逐命令细节: yu-cli help <command>
                                 # 或就地: yu-cli <command> --help
  yu-cli run <project-root> [--mode headless|desktop] [...]
  yu-cli serve <project-root> [--port 4173] [...]
  yu-cli dev <project-root>      # HMR 监督(改码重启,改 www 刷新)
  yu-cli case <project-root> --all | --case NAME [--update]
  yu-cli bench <project-root> [--frames N]
  yu-cli export <project-root> [out-dir]  # 导出文本/角色表(翻译用的稳定坐标表)
  yu-cli pack-translation <project-root> <translate.json> [out.yusub]  # 离线预编译翻译
  yu-cli unpack <project-root> [out-dir]  # 拆包/列目录(只读;给人和 AI 看真实数据)

命令:
  run     跑工程。缺省 headless(soft 后端,跑完即退,出报告/PNG/JSON);
          --mode desktop 开原生窗口(wgpu 优先,默认 feature,不单独编译)
  serve   本地 HTTP/WS 服务:服务端读数据并执行内核,浏览器只做呈现(架构 B)
  dev     监督 yu-serve 子进程:改 crates/**/*.rs → 重建重启;改 www/** → 刷新
  case    golden 用例执行器
  bench   帧耗时基准
  export  导出文本 / 角色表(CSV,UTF-8 BOM;不跑引擎)
  pack-translation  把 translate.json 离线预编译成 .yusub(消除启动期 JSON/隧道扫描)
  unpack  拆包/列目录(只读,不执行脚本;支持 --path 子树与 --list)
  help    本总览,或逐命令 help

全局参数:
  --log-level quiet|error|warn|info|debug|trace|verbose
                  覆盖 YU_LOG(默认 info:内核挂号/生命周期行默认可见;
                  quiet 压掉生命周期 Info;verbose 额外显示最低档
                  「正常但值得留痕」的事实,如幂等删除空操作);
                  也可 --log-level=X 形式。
  --color on|off|auto   控制台颜色(默认 auto:stderr 非终端时自动关并
                  在文件日志留原因;显式 on|off 优先于环境;
                  CLICOLOR_FORCE=1 强制 on,NO_COLOR 非空强制 off)。
                  也可 --color=X 形式。

数据入口(官方挂载规则):
  工程根下有 data/ 目录 = 开发工程(数据根 = data/);
  否则 = 发行版(数据根 = 工程根)。数据根及其 pac/ 下的全部
  *.ypf 按文件名挂载,后挂覆写先挂;update1..9.ypf 依次叠加。
  <project-root> 也可以直接是 .ypf 文件。

声音:
  出声只在 run --mode desktop(cpal 设备输出,平台 AudioOut 端口);
  headless/serve/case/bench 一律静音;@_OS_SOUND 注入口径恒 true。

构建:
  默认 feature=desktop(带窗口,一个 exe 两种模式);
  纯 headless/CI:cargo build -p yu-cli --no-default-features。
";

const RUN_HELP: &str = "\
yu-cli run · 跑工程(缺省 headless;--mode desktop 开原生窗口)

用法:
  yu-cli run <project-root> [--mode headless|desktop] [参数...]

共用参数(两种模式):
  --entry LABEL        入口标签(缺省 SYSTEM_START)
  --data PATH          数据入口覆盖(文件 = 显式基础包,目录 = 数据根)
  --script-key HEX     换钥作品显式指定脚本密钥(8 位十六进制,允许 0x
                       前缀与分隔符;缺省 = 启动时自动探测)
  --backend soft|wgpu  渲染后端(headless 缺省 soft;desktop 缺省 wgpu,
                       wgpu 失败自动回退 soft)
  --frames N           跑 N 帧停(desktop = 验收模式,到帧关窗)
  --shot PATH          最后一帧写 PNG
  --save-root DIR      存档根重定向(缺省工程根 save/)
  --save-codec zlib|snappy  强制存档块压缩层(缺省 = 盘上既有存档 →
                       引擎代号 YSSnp.dll → zlib;只影响写盘)
  --compat-mode auto|strict|loose  数据兼容模式(缺省 auto:先严格启动,
                       失败再宽松;loose 容忍补丁包旧索引哈希,只告警)
  --math3d-scale N     MATH3D 位置缩放(引擎构建级常量;官方 0.474 HD
                       构建 = 1.28;缺省自动识别官方 exe 构建指纹)
  --patch MODE         文本编码路线:auto(缺省,按产物识别)|
                       original | gbk | big5 | cp949 | cp1252 | utf8 |
                       tunnel(需 sjis_ext.bin)
  --translate PATH     运行时翻译文件(translate.json 或预编译 .yusub;
                       按 YSUB 魔数自动识别;按条目替换 WORD/角色名/选项/
                       外置剧本,文件外文本保持原样)
  --font FAMILY|PATH   宿主默认字体:family 名,或字体文件(.ttf/.otf/.ttc/
                       .otc;相对路径按工程根,文件里的 Bold/Italic 照常解析;
                       引擎默认名/空名映射到它,游戏内选其它字体仍生效;
                       查不到 = 回退引擎默认 family)。
                       补丁 hook.ini 的 FONTFILENAME 会自动加载并强制全部
                       FONT 请求(FONTCHANGER 同型),无需本参数
  --font-lock          配合 --font:恢复旧强制语义(忽略脚本/游戏内选择)
  --debug-mode on|off  @_DEBUGMODE 注入(缺省 off;desktop 缺省时亦读
                       环境变量 YURIS_DEBUG_MODE=1,DIV-L-001)

headless 专有(缺省模式):
  --until-visible      首个可绘制帧即停
  --until-frame N      跑到引擎第 N 帧
  --json PATH          最后一帧 display JSON 写盘
  --record-events on|off  事件录制(缺省 off;对拍时 on)
  --log-file PATH      JSONL 日志(内核 Diag sub=diag + 门面行 sub=log;
                       每轮截断)
  --diag-summary on|off  末尾诊断汇总(缺省 on;off 时 stderr 不出诊断行)

desktop 专有(--mode desktop;需默认 feature 构建):
  --width N  --height N  --fps N   窗口尺寸与帧率(缺省 60fps)
  --fullscreen  --pixel            全屏 / 像素整数缩放
  --title TEXT                     窗口标题(缺省 = 游戏标题 · YU-RIS <版本> · 内核 <版本>)
  --debug-ui                       启动即开 egui 调试面板(F1 切换)
  --no-sound                       不出声(@_OS_SOUND 注入口径不变)
  --script case.json               定时输入剧本(自动点击等)
  --reconcile                      wgpu 首帧与 soft 计数对账
  --log-file PATH                  宿主 JSONL 日志(缺省 %TEMP%/yu-cli-desktop.jsonl)
  --frame-stats CSV                逐帧耗时 CSV
  --profile-frames 1,4,340         指定帧打印 VM 命令耗时 top-10
  --spike-log PATH                 长帧自动取证日志(阶段耗时 + 本帧命令构成)
  --spike-ms 20                    长帧阈值(ms,work 口径;默认 20)
  --pump-cap N                     每任务每泵命令上限(DIV-HOST-002,诊断用)
  --panic-selftest N               panic 防线自测
  --step-frames N                  「推进 N 帧」的默认 N(默认 10;面板可改)
  --capture-dir DIR                步进器取证输出目录
                                   (默认 target/tmp/debug-ui/s<unix>)
  --paused                         启动即暂停(配合帧步进器定帧排查)
  --step-to N                      固定步长推进到逻辑帧 N 后暂停(--paused 的
                                   自动化版,每帧取证;排查「第 348 帧才出现」
                                   的现场用它)
  --record                         启动即录制:实时帧进内存环形缓冲(不写盘),
                                   F9 或退出时回溯落盘。适合「跑起来看到问题
                                   再按键」,不会因为晚按而丢现场

帧步进器(--debug-ui 下):
  F5 暂停/恢复   F6 推进 N 帧   F7 推进 1 帧
  F8 录制开关(自动暂停)        F9 抓取(环形缓冲落盘)
  两个暂停分开:手动暂停 + 录制自动暂停;任一为真引擎不 tick(逻辑帧
  与逻辑时钟都不走)。推进用固定步长(1000/fps),同一脚本第 N 帧在
  任何机器上画面一致 —— 复现眨眼这类中间帧就靠这个口径。
  证据:frames.jsonl 每行一帧(帧报告/渲染报告与跳过项/gfx 诊断含脚本
  pc/输入按下沿/声音层/op 目标分布/GPU 占用/渲染阶段微秒/屏幕指纹)
  + 整屏 PNG;录制中实时帧进环形缓冲,F9 回溯落盘,退出时补写。

宿主注入(BootConfig,全部显式给值):
  screen_color=32   @_SCREEN_COLOR(浏览器/桌面 32bpp)
  dx_mode=0         @_DXMODE(无 DX 分支)
  os_sound=true     @_OS_SOUND(注入恒 true;是否真出声由平台端口决定)
  media_readonly=0  @_MEDIA_READONLY
  record_events=off 默认关闭(首帧 129 万命令;对拍时 --record-events on)

示例:
  yu-cli run D:/game --frames 600 --shot out.png
  yu-cli run D:/game --mode desktop --fullscreen
";

const SERVE_HELP: &str = "\
yu-cli serve · 本地服务:服务端读数据并执行内核,浏览器只做呈现(架构 B)

用法:
  yu-cli serve <project-root> [--backend soft|wgpu] [--port 4173] [--no-open]
               [--entry LABEL] [--fps 60] [--record-events on|off]
               [--debug-mode on|off] [--data PATH] [--www DIR] [--diag-ws]
               [--font FAMILY|PATH] [--font-lock] [--log-file PATH] [--max-step-ms N]
               [--patch MODE] [--translate PATH] [--compat-mode auto|strict|loose]

说明:
  启动后打印 http://127.0.0.1:<port>/,默认打开浏览器。
  WebSocket /ws:帧下发 + 输入/控制;SSE /events:HMR reload。
  --diag-ws 额外开 /diag 通道(500ms 推诊断快照:等待任务/挂号表/域计数)。
  --log-file JSONL 日志(内核 Diag + 门面行;每轮截断;关闭时打汇总)。
  --max-step-ms 调试用:实时逻辑时钟单步上限(默认关 = 不截断,墙钟语义)。
  --translate PATH 运行时翻译文件(translate.json 或 .yusub;文件外文本保持原样)。
  --compat-mode 数据兼容模式(auto 先严格、失败再宽松;loose 只告警)。
  服务端读数据并执行内核;浏览器不下载整包。
";

const DEV_HELP: &str = "\
yu-cli dev · HMR 监督

用法:
  yu-cli dev <project-root> [--port 4173] [--no-open] [--backend soft|wgpu]
              [--debug-mode on|off]

说明:
  监督 yu-serve 子进程:改 crates/**/*.rs → 重建并重启;改 www/** → 页面刷新。
";

const CASE_HELP: &str = "\
yu-cli case · golden 用例执行器

用法:
  yu-cli case <project-root> --all | --case NAME [--update] [--debug-mode on|off]
              [--bench] [--profile-all] [--trace-frames FROM..TO]
              [--shot-frames 900,1200] [--translate PATH]

诊断(原 YURIS_CASE_* 环境变量):
  --bench              逐帧 tick 耗时 + 命令成本汇总
  --profile-all        VM 命令计时全量采样(默认 1/32 抽样;配合 --bench)
  --trace-frames A..B  逐帧画面签名(诊断「只闪一帧」)
  --shot-frames CSV    指定帧写 PNG 到 target/tmp
";

const BENCH_HELP: &str = "\
yu-cli bench · 帧耗时基准

用法:
  yu-cli bench <project-root> [--frames N] [--debug-mode on|off]
";

const EXPORT_HELP: &str = "\
yu-cli export · 导出文本 / 角色表(翻译与运行时文本 hook 的输入)

用法:
  yu-cli export <project-root> [out-dir] [--text-codec auto|cp932|gbk|big5|cp949|cp1252|utf8]
                [--format csv|translate-json] [--script-key HEX] [--data PATH]
                [--no-literals] [--runtime-characters] [--runtime-ticks N]
                [--text-profile PATH]

输出(--format csv 缺省;UTF-8 BOM,路径相对 out-dir):
  --format translate-json  只写 translate.json:角色表 + 正文,每条带空译文槽;
                           不产生 literals/CSV/人读副本
  --format csv             完整 CSV(text/literals/scenario/characters + 人读副本)
  manifest.json     工程/密钥/codec/计数/跳过与告警
  text.csv          编译脚本 `WORD` 文本(script_id + pc)
  literals.csv      脚本字符串常量(非 WORD 的 UI/绘制文本;--no-literals 关闭)
  scenario.csv      555 外置剧本台词(宏/裸文本/行内文本;variant + 文件 + 行号)
  characters.csv    角色名表(variant + table + 序号;含 characters_<variant>.csv)
  characters_runtime.csv  运行时注册表验证(--runtime-characters)
  text/ scenario/   人读副本(UTF-8)

坐标稳定:
  WORD       = script_id + pc
  字符串常量 = script_id + pc + window + segment
  外置剧本   = variant + 相对路径 + 行号
  角色表     = variant + table(定义脚本源路径)+ 定义顺序序号

说明:
  --text-codec auto(缺省)先采样 `WORD`,没有 WORD(555 框架脚本)再采样
  基准剧本文本,最后才用普通脚本字符串常量(只收非 ASCII 占比 >=30% 的串),
  在 CP932/GBK/UTF-8 间裁决(Big5/CP949/CP1252 需显式指定);整池严格合法 UTF-8
  且含多字节时判 UTF-8,否则平局或出现全角假名回退 CP932;外置剧本按目录
  变体固定
  (sc_cn_ = GBK、sc_tw_ = Big5)。
  解码失败逐字节计数写入 manifest.json 的 warnings,不静默替换。
  缺表/缺脚本显式列出,不空跑通过。
  --runtime-characters  boot 后跑启动链(--runtime-ticks,缺省 600 帧),按静态
  角色名匹配运行时 STR 数组并写 characters_runtime.csv;boot 失败只 warning,
  不影响静态导出。
  --text-profile PATH  显式 text_pipeline profile(JSON);提供 name_api/
  mark_api/arg_mapping/marks/ruby/two_part 等语义。缺省 = 不做名字/标记语义
  导出,只导出正文/literals/choices。
";

const PACK_TRANSLATION_HELP: &str = "\
yu-cli pack-translation · 离线预编译翻译(translate.json → .yusub)

用法:
  yu-cli pack-translation <project-root> <translate.json> [out.yusub]
                          [--patch auto|original|gbk|big5|cp949|cp1252|utf8|tunnel]
                          [--data PATH] [--script-key HEX]

说明:
  在宿主上执行一次完整的翻译装载编码(JSON 解析、坐标去重、CP932 源码双字节对
  扫描、SJIS 隧道分配与字符串编码),把结果坐标表与合并后的隧道表写成二进制
  .yusub(魔数 YSUB,版本 1),并在写盘前做解码+重编码逐字节自检。

  --patch 缺省 auto(与游戏根产物识别一致);必须与运行时 `--patch` 的显示编码
  一致。如果 `translate.json` 依赖游戏根 `sjis_ext.bin` 或 `auto` 识别的隧道表,
  在目标机器/同一工程根上打包即可把合并隧道表内嵌进 `.yusub`。

  out.yusub 缺省为 `<translate.json 所在目录>/translate.yusub`。

  打包后直接把 `--translate` 指向 `.yusub` 即可(按 YSUB 魔数或 .yusub 扩展名
  自动识别,run / serve / desktop / case / Android run-config.json 均适用);
  宿主侧同样只需把路径交给 `EngineOptions::translate`。

示例:
  yu-cli pack-translation D:/game D:/patch/translate.json
  yu-cli run D:/game --patch original --translate D:/patch/translate.yusub
";

const UNPACK_HELP: &str = "\
yu-cli unpack · 把工程数据入口按原目录树拆到本地(只读,不执行脚本)

用法:
  yu-cli unpack <project-root> [out-dir] [--path VIRTUAL] [--data PATH]
                [--name-codec cp932|gbk|big5|cp949|cp1252|utf8]
                [--list] [--force]

说明:
  <project-root> 与 export 相同:开发工程 data/ 优先,发行版根目录其次;
  也可以直接给 .ypf 文件。拆出来的是引擎实际读到的**合并后字节**:
  散盘叠层、updateN.ypf、pac/ 下的基础包都按官方挂载顺序叠好。

  out-dir 省略时只列目录(等价 --list);目录非空时拒绝,确认覆盖加 --force。
  --path 只拆一个子树或单个文件(虚拟路径,如 ysbin / data/script/UserDefine)。
  --name-codec 决定包内文件名按哪张码表解码(缺省 cp932);GBK/UTF-8 汉化
               包用 --name-codec gbk / utf8。
  --list 只列文件虚拟路径与大小,不落盘;即使给了 out-dir 也忽略。
  --data 显式指定数据根(跳过工程根自动发现)。
  虚拟路径按引擎查找键归一:ASCII 转小写、`\\` 与 `/` 等价、`.`/`..` 折叠;
  因此 manifest 里是引擎实际读到的键,不是包内原始字节名。

输出:
  <out>/<目录树>                  按包内路径还原的文件
  <out>/unpack-manifest.jsonl     每项一行: path/kind/size/target/status
  <out>/unpack-summary.json       统计与错误;失败项非零退出

用途:
  给翻译/逆向分析提供可 grep 的真实语料,例如:
  yu-cli unpack <game> .tmp/unpacked --path ysbin --name-codec cp932
  然后直接看 data/script/UserDefine/キャラ名定義.txt、メイン定義.txt 与
  es_CharName.yst / es_Text.yst 的官方写法,再据此写 text-profile。
";
