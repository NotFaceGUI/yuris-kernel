//! 端到端回归:日志文件必须真的收到 `info` 行(issue #5 的根因)。
//!
//! 旧实现里门槛被 `Once::call_once` 锁死在第一次 `init`,`quiet=true` 的
//! 冷启动把门槛定成 `Warn` 之后,无论壳再怎么开「调试日志」,文件里也永远
//! 只有 warn —— 用户交上来的日志看起来"格式正确",实际一条内核诊断都没有,
//! 排查据此得出的结论全是错的。
//!
//! 这个用例走真实路径(`init` → `set_file` → `log::info!` → `flush`),
//! 断言文件里出现那条 info。**它失败就意味着线上日志不可信。**
//!
//! # 为什么只有一个 `#[test]`
//!
//! `log` 的全局 logger 是**进程级单例**,而同一测试二进制里的用例是并行
//! 跑的。两个用例各自 `init` 不同门槛会互相覆盖(实测:一个断言 logcat
//! 应为 `Warn`,另一个用例刚把进程门槛改成了 `Info`)。这里把时序写进
//! 单个用例,顺序严格可控。

use yu_host_android::logging;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("yu-log-test-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

#[test]
fn file_threshold_is_independent_of_quiet_and_survives_restart() {
    // ---- 第一轮:模拟发布模式冷启动 ----
    // `quiet=true` → logcat 门槛 Warn;用户同时开了「调试日志」→ 文件 info。
    logging::init(log::Level::Warn);
    let dir = temp_dir("a");
    let path = dir.join("yu-kernel.jsonl");
    let _ = std::fs::remove_file(&path);
    logging::set_file(&path, log::Level::Info).expect("挂日志文件");

    // 两个出口的门槛必须彼此独立 —— 这正是旧实现缺的。
    assert_eq!(
        logging::file_level(),
        Some(log::Level::Info),
        "文件门槛必须是配置的 info,不能被 quiet 压成 warn"
    );
    assert_eq!(
        logging::logcat_level(),
        Some(log::Level::Warn),
        "logcat 仍应受 quiet 约束"
    );

    // issue #5 缺失的正是这一类行(影片后端全部用 info)。
    log::info!(target: "yu-kernel", "[movie] libav 7.1.1 解码:op.wmv 音频=wmav2 48000Hz 2ch");
    log::warn!(target: "yu-kernel", "[movie] 影片有音轨但没有可用音频解码器");
    logging::flush();

    let text = std::fs::read_to_string(&path).expect("日志文件应已创建");
    assert!(
        text.contains("[movie] libav 7.1.1 解码"),
        "info 行必须落进文件(issue #5 的根因):\n{text}"
    );
    assert!(
        text.contains("[movie] 影片有音轨但没有可用音频解码器"),
        "warn 行同样要在:\n{text}"
    );
    // 行首级别标记是 grep 的依据(E/W/I/D/T)。
    assert!(
        text.lines().any(|line| line.starts_with("[I] ")),
        "info 行必须带 [I] 标记,否则用户按级别 grep 不到:\n{text}"
    );

    // ---- 第二轮:进程内重启,门槛换档 ----
    // 壳换游戏不清进程,`start → shutdown → start` 是正常路径;旧实现
    // 在这里保持第一次的门槛,换档永远不生效。
    logging::init(log::Level::Info); // 这次不是 quiet
    logging::set_file(&path, log::Level::Trace).expect("换档到 verbose");
    assert_eq!(
        logging::file_level(),
        Some(log::Level::Trace),
        "重开后门槛必须跟随新配置"
    );
    assert_eq!(
        logging::logcat_level(),
        Some(log::Level::Info),
        "logcat 也要跟着新配置放宽"
    );

    log::trace!(target: "yu-kernel", "[movie] trace-level probe");
    // 依赖的 debug/trace 必须被挡在文件外(issue #5 续:328MB 刷屏)。
    log::trace!(target: "wgpu_core", "dependency trace must not land");
    log::debug!(target: "naga", "dependency debug must not land");
    logging::flush();

    let text = std::fs::read_to_string(&path).expect("日志文件应存在");
    assert!(
        text.contains("trace-level probe"),
        "verbose 档下内核 trace 行必须能落盘(静态过滤不能比动态门槛更严):\n{text}"
    );
    assert!(
        !text.contains("dependency trace must not land"),
        "依赖 crate 的 trace 不该进文件(328MB 就是它们刷的):\n{text}"
    );
    assert!(
        !text.contains("dependency debug must not land"),
        "依赖 crate 的 debug 不该进文件:\n{text}"
    );

    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}
