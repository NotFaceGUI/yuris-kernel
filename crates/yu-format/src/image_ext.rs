//! `yscfg` 图像扩展码 → 扩展名(单一真值表)。
//!
//! 两代码表不同:
//!
//! - 0.495 及更早(`FUN_0040c9b4`):
//!   `1=.png 2=.bmp 3=.jpg 4=.gif 5=.psb`;
//! - 0.500(`FUN_0046fb18`,`<v500-relirium>` 反编译 + `yscfg` 实测):
//!   `1=.bmp 2=.png 3=.jpg 4=.gif 5=.ydg 6=.webp 7=.jxl 8=.qoi 9=.avif`。
//!
//! 渲染侧(`yu-gfx::ImageFormat::from_code*`)与 VM 侧尺寸探测
//! (`resolve_asset_size`)必须用同一张表:一边认 `.ydg` 一边不认,会出现
//! 「渲染器画得出、`CGINFO[SX/SY]` 却为 0」——按钮命中矩形退化成点,
//! 点击永远不生效。

use crate::Codec;

/// 最后一个路径组件，分隔符只在**单字节字符**位置上生效。
///
/// 不能对原始字节直接 `rsplit(b'\\')`：CP932 的尾字节区间(`0x40..=0x7E`)
/// 含 `\`(`0x5C`)，`ソ`=`83 5C`、`表`=`95 5C` 会被劈成两段，`cg/ソ.png`
/// 的“最后组件”会只剩 `.png`，随即被判成“无扩展名”。
pub fn last_component(key: &[u8], codec: Codec) -> &[u8] {
    let mut start = 0;
    let mut i = 0;
    while i < key.len() {
        let step = codec.char_len_at(key, i);
        if step == 1 && (key[i] == b'/' || key[i] == b'\\') {
            start = i + 1;
        }
        i += step;
    }
    &key[start..]
}

/// 最后一个路径组件是否带扩展名(`.` 不在首位)。
pub fn has_extension(key: &[u8], codec: Codec) -> bool {
    let name = last_component(key, codec);
    match name.iter().rposition(|&b| b == b'.') {
        Some(0) | None => false,
        Some(_) => true,
    }
}

/// 尾部 ASCII 后缀比较（大小写不敏感）。
pub fn ends_with_ascii_ci(name: &[u8], suffix: &[u8]) -> bool {
    name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// 去掉已知图像扩展名(ASCII,大小写不敏感)。
pub fn strip_image_extension(text: &str) -> &str {
    const EXTS: [&str; 10] = [
        ".png", ".bmp", ".jpg", ".jpeg", ".gif", ".psb", ".ydg", ".jxl", ".qoi", ".avif",
    ];
    let bytes = text.as_bytes();
    for ext in EXTS {
        if bytes.len() > ext.len()
            && bytes[bytes.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
        {
            // 后缀首字节 `.` 是 ASCII ⇒ 切点在字符边界。
            return &text[..bytes.len() - ext.len()];
        }
    }
    text
}

/// 版本带:0.500 换代表。
#[must_use]
pub const fn extension(code: u8, v500: bool) -> Option<&'static str> {
    if v500 {
        match code {
            1 => Some(".bmp"),
            2 => Some(".png"),
            3 => Some(".jpg"),
            4 => Some(".gif"),
            5 => Some(".ydg"),
            6 => Some(".webp"),
            7 => Some(".jxl"),
            8 => Some(".qoi"),
            9 => Some(".avif"),
            _ => None,
        }
    } else {
        match code {
            1 => Some(".png"),
            2 => Some(".bmp"),
            3 => Some(".jpg"),
            4 => Some(".gif"),
            5 => Some(".psb"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v500_code_table_swaps_first_two_and_adds_ydg() {
        assert_eq!(extension(1, true), Some(".bmp"));
        assert_eq!(extension(2, true), Some(".png"));
        assert_eq!(extension(5, true), Some(".ydg"));
        assert_eq!(extension(6, true), Some(".webp"));
        assert_eq!(extension(5, false), Some(".psb"));
        assert_eq!(extension(6, false), None);
    }
}
