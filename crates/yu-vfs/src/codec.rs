//! 字节级行扫描参数。
//!
//! 路径归一和名字比较是**字节级**操作,但多字节字符的步进表随编解码器不同:
//! CP932 的 0xA1–0xDF 是半角片名单字节,GBK 同区间却是前导字节;更关键的是
//! CP932 的 trail 字节可以取 0x5C(`\`),若按裸字节折分隔符会把一个日文字符
//! 劈成两段。判据本体统一在 [`yu_format::Codec`](yu_format::Codec);本模块
//! 历史只保留 `yu_vfs::Codec` 的再导出与回归测试,不再维护第二份 lead/trail 表。

pub use yu_format::Codec;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp932_halfwidth_kana_is_not_a_lead() {
        assert!(!Codec::Cp932.is_lead(0xa1));
        assert!(!Codec::Cp932.is_lead(0xdf));
        assert!(Codec::Cp932.is_lead(0x81));
        assert!(Codec::Cp932.is_lead(0xe0));
        assert!(!Codec::Cp932.is_lead(0xfd));
    }

    #[test]
    fn gbk_covers_0x81_through_0xfe() {
        assert!(Codec::Gbk.is_lead(0x81));
        assert!(Codec::Gbk.is_lead(0xfe));
        assert!(!Codec::Gbk.is_lead(0x80));
        assert!(!Codec::Gbk.is_lead(0xff));
    }

    #[test]
    fn cp932_backslash_can_be_a_trail_byte() {
        assert!(Codec::Cp932.is_trail(0x5c));
        assert!(Codec::Gbk.is_trail(0x5c));
        assert!(Codec::Big5.is_trail(0x5c), "Big5 尾字节含 0x40..=0x7E");
    }

    #[test]
    fn big5_shares_gbk_lead_range_but_not_trail_holes() {
        assert!(Codec::Big5.is_lead(0x81));
        assert!(Codec::Big5.is_lead(0xfe));
        assert!(!Codec::Big5.is_lead(0x80));
        // CP950 的 0x80..=0xA0 尾字节区是空洞,GBK 在 0x80 段合法。
        assert!(!Codec::Big5.is_trail(0x80));
        assert!(!Codec::Big5.is_trail(0xa0));
        assert!(Codec::Big5.is_trail(0xa1));
        assert!(Codec::Big5.is_trail(0xfe));
        assert_eq!(Codec::Big5, yu_format::Codec::Big5);
    }
}
