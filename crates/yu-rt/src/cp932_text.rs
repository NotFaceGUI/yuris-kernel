//! CP932 字符边界工具 —— **按字节字符水平**的脚本字符串操作唯一入口。
//!
//! 官方脚本字符一律是 **CP932 原始字节**(`Value::Str(Vec<u8>)`),不是
//! UTF-8 也不是 `String`。双字节字符由 lead byte 范围判定;具体边界规则
//! 统一委托 [`yu_format::Codec::Cp932`](yu_format::Codec),本模块只保留
//! 历史函数名与单元测试,不再维护第二份字符判定表。

use yu_format::Codec;

const CP932: Codec = Codec::Cp932;

/// 是否为 CP932 双字节字符的 lead byte。
#[inline]
pub fn is_lead(byte: u8) -> bool {
    CP932.is_lead(byte)
}

/// 从 `i` 开始的字符宽度(字节数):lead + 合法后继 ? 2,否则 1。
///
/// 截断尾随 lead(位于字符串末尾、后面没有后继)按 1 字节处理,保证前进
/// 不越界、不死循环。
#[inline]
pub fn char_len_at(bytes: &[u8], i: usize) -> usize {
    CP932.char_len_at(bytes, i)
}

/// 按字符切分返回每段 `(start, end)` 字节区间。
pub fn spans(bytes: &[u8]) -> Vec<(usize, usize)> {
    CP932.char_spans(bytes)
}

/// 字符总数(CP932 计数)。
pub fn char_count(bytes: &[u8]) -> usize {
    CP932.char_count(bytes)
}

/// 按**字符**位置取子串(0 起,`end` 不含)。
pub fn slice_chars(bytes: &[u8], start: usize, end: usize) -> Vec<u8> {
    CP932.slice_chars(bytes, start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp932_lead_bytes_are_two_byte_chars() {
        let s = vec![0x83, 0x54, 0x81, 0x5b, 0x83, 0x4e, 0x83, 0x8b];
        assert_eq!(char_count(&s), 4, "「テスト」4 个 CP932 字符");
        assert_eq!(slice_chars(&s, 0, 4), s);
        assert_eq!(slice_chars(&s, 0, 1), vec![0x83, 0x54]);
        assert_eq!(slice_chars(&s, 1, 2), vec![0x81, 0x5b]);
    }

    #[test]
    fn mixed_ascii_and_double_byte() {
        let s = vec![b'a', 0x83, 0x54, b'b'];
        assert_eq!(char_count(&s), 3);
        assert_eq!(slice_chars(&s, 0, 2), vec![b'a', 0x83, 0x54]);
        assert_eq!(slice_chars(&s, 1, 3), vec![0x83, 0x54, b'b']);
    }

    #[test]
    fn truncated_trailing_lead_is_single() {
        let s = vec![b'A', 0x83];
        assert_eq!(char_count(&s), 2);
        assert_eq!(spans(&s), vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn out_of_range_slices_are_empty() {
        let s = vec![0x83, 0x54];
        assert!(slice_chars(&s, 5, 9).is_empty());
        assert!(slice_chars(&s, 2, 1).is_empty());
    }
}
