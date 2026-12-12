//! 从官方引擎 exe 的构建指纹识别 `VARINFO[SJISCODE]` 的汉化补丁伪码。
//!
//! 证据:`<v555-pieces>` 汉化 exe(v555)VA `0x455b10` 把
//! `shl eax,8 / movzx ecx,[edx+1] / add eax,ecx` 改成
//! `mov eax,0x824F`;对应汉化包没有重编译 `es_scenario_lexer.yst`
//! (仍判 `0x81..0x9F`/`0xE0..0xFC`)。
//!
//! 这是**构建指纹**,不是按游戏名/版本猜:官方 v555 原版 exe(如
//! `<game-c>`)仍是真实的 `(lead << 8) | trail`,不能替它改成固定值——
//! 官方 `全角文字表示処理.txt`(字体/字形页计算)逐字依赖真实字符码,
//! 伪码会让所有汉字落到同一字形格(实机表现为一排点)。
//!
//! 指纹 = 32 位 `MOV EAX, imm32`(`B8 4F 82 00 00`)。只扫工程根一层
//! `*.exe`(排除安装器/设置器),与 `math3d_scale` 同为构建级常量识别。

use std::path::{Path, PathBuf};

/// 官方补丁 exe 返回的固定 `SJISCODE` 值。
pub const FAKE_SJISCODE: u16 = 0x824F;

/// `MOV EAX, 0x824F`(x86,5 字节)。
const PATCH: [u8; 5] = [0xB8, 0x4F, 0x82, 0x00, 0x00];

/// 超过这个大小的 exe 不扫(补丁加载器/资源包不是官方引擎)。
const MAX_EXE_BYTES: u64 = 64 * 1024 * 1024;

/// 扫描工程根下的官方 exe,命中补丁指纹时返回 `(伪码, exe 路径)`。
///
/// 只看工程根一层(`*.exe`),按文件名排序保证确定性;跳过安装器/
/// 设置器等辅助 exe 与超过 [`MAX_EXE_BYTES`] 的文件。
pub fn detect(project_root: &Path) -> Option<(u16, PathBuf)> {
    let mut exes: Vec<PathBuf> = std::fs::read_dir(project_root)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let name = path.file_name()?.to_str()?;
            if !name.to_ascii_lowercase().ends_with(".exe") {
                return None;
            }
            if crate::patch::is_helper_exe(&path) {
                return None;
            }
            let len = entry.metadata().ok()?.len();
            (len > 0 && len <= MAX_EXE_BYTES).then_some(path)
        })
        .collect();
    exes.sort();
    for path in exes {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if has_patch(&bytes) {
            return Some((FAKE_SJISCODE, path));
        }
    }
    None
}

/// 单文件指纹:出现 `MOV EAX, 0x824F`。
fn has_patch(bytes: &[u8]) -> bool {
    bytes.windows(PATCH.len()).any(|window| window == PATCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_mov_eax_824f() {
        assert!(has_patch(&[0x90, 0xB8, 0x4F, 0x82, 0x00, 0x00, 0xC3]));
        assert!(!has_patch(&[0x90, 0xB8, 0x4F, 0x82, 0x00, 0x01, 0xC3]));
        assert!(!has_patch(b"not a pe"));
    }

}
