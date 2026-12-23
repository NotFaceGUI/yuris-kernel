//! CLI 复用统计 helper(`bench` / `case` 共用分位数口径,输出格式不变)。

/// 已排序样本的百分位(`pct` 取 0..=100;空集返回 0)。
pub fn sorted_percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((pct / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

/// 对样本就地排序后取百分位。
pub fn percentile(samples: &mut [f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sorted_percentile(samples, pct)
}
