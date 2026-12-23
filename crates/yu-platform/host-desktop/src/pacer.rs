//! F1 桌面实时节拍器:对齐官方 `0x41aa70` 的 16.16ms 周期与
//! `FPS[SKIP]` 下一 tick 呈现跳过判定。
//!
//! 证据(见任务书 §1.1):
//! - 目标周期 `0x3e80000 / fps`(16.16 定点毫秒;`0x3e80000 = 1000ms << 16`);
//! - 提前则 Sleep;滞后时 `excess = elapsed - target`;
//! - `excess >= 250ms` 清零(不置 skip),否则
//!   `skip_next = (excess >= 3 * target) && FPS[SKIP]`;
//! - skip 标志只作用于**下一 tick** 的 render/present/窗口更新,
//!   不跳过 VM tick/命令/状态/逻辑帧。
//!
//! 本模块只做纯计算,便于单测阈值/边界;宿主负责实际 `WaitUntil` 与调用
//! `Engine::tick_realtime_skip_render`。

use std::time::Duration;

/// 16.16 定点毫秒:1000ms 的整数表示(`0x3e80000`)。
const FULL_MS_Q16: u64 = 1000 << 16;
/// 官方 `0xfa`(250ms)阈值,16.16 定点。
const RESET_EXCESS_Q16: u64 = 250 << 16;

/// 一帧节拍判定结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PaceStep {
    /// 下一 tick 是否跳过 render/present/窗口更新。
    pub skip_next: bool,
    /// 本帧提前完成时的剩余睡眠时间(16.16 定点毫秒);滞后为 0。
    pub sleep_q16: u64,
    /// 滞后超过 250ms,清零节拍相位(不置 skip)。
    pub reset: bool,
    /// 本帧目标周期(16.16 定点毫秒)。
    pub target_q16: u64,
    /// 本帧实测工作耗时(16.16 定点毫秒)。
    pub elapsed_q16: u64,
}

/// 官方 `0x3e80000 / fps`:周期(16.16 定点毫秒)。
pub(crate) fn target_q16(fps: u32) -> u64 {
    FULL_MS_Q16 / u64::from(fps.max(1))
}

/// `Duration` → 16.16 定点毫秒(饱和到 `u64::MAX`)。
pub(crate) fn duration_q16(elapsed: Duration) -> u64 {
    let q = elapsed.as_nanos().saturating_mul(65_536) / 1_000_000;
    u64::try_from(q).unwrap_or(u64::MAX)
}

/// 16.16 定点毫秒 → `Duration`(截断到纳秒)。
pub(crate) fn q16_to_duration(q16: u64) -> Duration {
    let nanos = u128::from(q16) * 1_000_000 / 65_536;
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// 官方节拍判定(纯函数):
/// - `elapsed < target`:提前,返回剩余睡眠 `target - elapsed`,不置 skip;
/// - `elapsed >= target`:滞后,`excess = elapsed - target`;
///   - `excess >= 250ms`:清零(`reset=true`),不置 skip;
///   - 否则 `skip_next = skip_enabled && excess >= 3 * target`。
pub(crate) fn decide(fps: u32, skip_enabled: bool, elapsed_q16: u64) -> PaceStep {
    let target = target_q16(fps);
    if elapsed_q16 < target {
        return PaceStep {
            skip_next: false,
            sleep_q16: target - elapsed_q16,
            reset: false,
            target_q16: target,
            elapsed_q16,
        };
    }
    let excess = elapsed_q16 - target;
    if excess >= RESET_EXCESS_Q16 {
        return PaceStep {
            skip_next: false,
            sleep_q16: 0,
            reset: true,
            target_q16: target,
            elapsed_q16,
        };
    }
    PaceStep {
        skip_next: skip_enabled && excess >= target.saturating_mul(3),
        sleep_q16: 0,
        reset: false,
        target_q16: target,
        elapsed_q16,
    }
}

/// 宿主持有的节拍状态:保存上一 tick 判出的"下一 tick skip"标志,
/// 消费一次即清零(官方 `[0x5d1760]` 下一 tick 语义)。
#[derive(Clone, Debug, Default)]
pub(crate) struct FramePacer {
    skip_next: bool,
    pub(crate) last: Option<PaceStep>,
}

impl FramePacer {
    /// 当前待消费的 skip 标志是否置位。
    pub(crate) fn pending_skip(&self) -> bool {
        self.skip_next
    }

    /// 取走并清零下一 tick 的 skip 标志。
    pub(crate) fn take_skip(&mut self) -> bool {
        std::mem::take(&mut self.skip_next)
    }

    /// 丢弃待消费标志(暂停/固定步长/冻结后不沿用旧的 skip)。
    pub(crate) fn clear_pending(&mut self) {
        self.skip_next = false;
    }

    /// 一帧结束:按实测工作耗时判下一 tick 的 skip 与剩余睡眠。
    pub(crate) fn finish_frame(
        &mut self,
        fps: u32,
        skip_enabled: bool,
        elapsed: Duration,
    ) -> PaceStep {
        let step = decide(fps, skip_enabled, duration_q16(elapsed));
        self.skip_next = step.skip_next;
        self.last = Some(step);
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_period_matches_fixed_point_division() {
        assert_eq!(target_q16(60), 1_092_266);
        assert_eq!(target_q16(120), 546_133);
        assert_eq!(target_q16(1), 65_536_000);
        assert_eq!(target_q16(60), 0x3e80000 / 60);
    }

    #[test]
    fn ahead_frame_sleeps_remaining_time() {
        let target = target_q16(60);
        let step = decide(60, true, target / 2);
        assert!(!step.skip_next);
        assert_eq!(step.sleep_q16, target - target / 2);
        assert!(!step.reset);
    }

    #[test]
    fn skip_threshold_is_four_times_frame_time() {
        let target = target_q16(60);
        // lag 0/1/2/3 倍(总帧长 1/2/3/4 倍 target):4 倍正好 excess==3*target。
        for mult in 1..=3u64 {
            let step = decide(60, true, target * mult);
            assert!(!step.skip_next, "mult={mult} 不应置 skip");
            assert!(!step.reset);
            assert_eq!(step.sleep_q16, 0);
        }
        let at = decide(60, true, target * 4);
        assert!(at.skip_next, "elapsed=4*target => excess=3*target 应置 skip");
        assert!(!at.reset);
        let below = decide(60, true, target * 4 - 1);
        assert!(!below.skip_next, "低于 3*target 一单位不置 skip");
        // 脚本 SKIP=0 时再滞后也不置 skip。
        assert!(!decide(60, false, target * 4).skip_next);
    }

    #[test]
    fn excess_at_or_over_250ms_resets_without_skip() {
        let target = target_q16(60);
        let exact = decide(60, true, target + RESET_EXCESS_Q16);
        assert!(exact.reset, "excess==250ms 清零");
        assert!(!exact.skip_next);
        let huge = decide(60, true, target + RESET_EXCESS_Q16 * 4);
        assert!(huge.reset);
        assert!(!huge.skip_next);
        assert_eq!(huge.sleep_q16, 0);
    }

    #[test]
    fn skip_flag_only_affects_next_tick_once() {
        let mut pacer = FramePacer::default();
        let target = target_q16(60);
        let slow = pacer.finish_frame(60, true, q16_to_duration(target * 4 + 2));
        assert!(slow.skip_next);
        assert!(pacer.pending_skip());
        assert!(pacer.take_skip(), "下一 tick 消费一次 skip");
        assert!(!pacer.take_skip(), "再下一次 tick 不沿用");
        assert!(!pacer.pending_skip());
        let fast = pacer.finish_frame(60, true, q16_to_duration(target / 4));
        assert!(!fast.skip_next);
        assert!(!pacer.pending_skip());
    }

    #[test]
    fn duration_q16_roundtrip_is_stable() {
        let target = target_q16(60);
        let d = q16_to_duration(target);
        let q = duration_q16(d);
        assert!(q.abs_diff(target) <= 1, "q16 roundtrip {q} vs {target}");
        assert_eq!(duration_q16(Duration::ZERO), 0);
    }
}
