//! 查找键归一。
//!
//! 只做两件事: 分隔符 `\`/`/` 统一、ASCII A–Z 折叠。
//!
//! **按字节处理,不按编解码器跳双字节**(2026-11-29 证据修正)。官方引擎
//! 对路径只做逐字节比较,没有“前导字节表”概念;本仓库旧实现按码表
//! 跳双字节,遇到**包内文件名是 GBK 编码而查找用 CP932 码表**的工程
//! (`<v555-patches>` 汉化版:`cgsysf/<GBK 字体目录>/38/fnt_s38_n<no>.webp`)
//! 时,GBK 尾字节 `0xE5` 把后面的 `\` 当尾字节吞掉,而查询侧用 `/` 时
//! 被吞的是 `/`,两边归一结果不一致 ⇒ 字形图全部查不到,菜单动态文字
//! 整屏消失。反过来,CP932 文件名里尾字节恰好是 `0x5C` 的多字节字符
//! 在官方也只是字节 `0x5C`,与分隔符没有区别;逐字节统一对条目名和
//! 查询两侧自洽,是唯一与官方一致的口径。
//!
//! `.`/`..` 组件做**词法归一**(官方脚本会用 `cgsys/../system/...` 这类
//! 写法构造包内路径):`.` 跳过,`..` 弹出上一个组件。安全不变量改为
//! **归一后不得逃出挂载根**——栈空时遇到 `..` 仍然拒绝;归一过程中的
//! 弹出只作用于本次路径的前缀组件,不会越过根。

use crate::codec::Codec;
use std::borrow::Borrow;
use yu_log::{code, Boundary, Diag};

/// 归一后的字节查找键。空键表示挂载根。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LookupKey(Vec<u8>);

/// 允许 `HashMap<LookupKey, _>::get(bytes)` 直接按归一字节查询,免去
/// 构造临时键。`LookupKey` 的派生 `Hash` 走 `Vec<u8>`,而 `Vec<u8>` 的
/// `Hash` 就是对 `[u8]` 的哈希(长度前缀 + 原始字节),与 `[u8]` 一致;
/// `Eq` 同样按字节比较,满足 `Borrow` 的一致性要求。
impl Borrow<[u8]> for LookupKey {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl LookupKey {
    /// 根键(空路径)。
    pub fn root() -> Self {
        Self(Vec::new())
    }

    /// 从原始路径字节构造。空路径、纯分隔符都归一为根。
    ///
    /// 单遍扫描直接写入目标缓冲并折叠 `.`/`..`,不再为每个路径分量建
    /// 临时 `Vec<Vec<u8>>`/`Vec<u8>`(大封包目录构建与资产查询热点)。
    pub fn new(raw: &[u8], codec: Codec) -> Result<Self, Diag> {
        if raw.contains(&0) {
            return Err(path_error(raw, "NUL byte in lookup key"));
        }
        let mut bytes = Vec::with_capacity(raw.len());
        let mut starts: Vec<usize> = Vec::new();
        let mut i = 0usize;
        while i < raw.len() {
            let start = i;
            while i < raw.len() && raw[i] != b'/' && raw[i] != b'\\' {
                i += 1;
            }
            let component = &raw[start..i];
            if !component.is_empty() {
                if component == b"." {
                    // 当前目录:归一化时忽略。
                } else if component == b".." {
                    let Some(previous) = starts.pop() else {
                        return Err(path_error(
                            raw,
                            "`..` escapes the mount root after lexical normalization",
                        ));
                    };
                    bytes.truncate(previous.saturating_sub(1));
                } else {
                    if !bytes.is_empty() {
                        bytes.push(b'/');
                    }
                    starts.push(bytes.len());
                    let mut j = 0usize;
                    while j < component.len() {
                        let b = component[j];
                        if b >= 0x80 && codec.is_lead(b) && j + 1 < component.len() {
                            bytes.push(b);
                            bytes.push(component[j + 1]);
                            j += 2;
                        } else {
                            bytes.push(b.to_ascii_lowercase());
                            j += 1;
                        }
                    }
                }
            }
            if i >= raw.len() {
                break;
            }
            i += 1; // 跳过 `/` 或 `\` 分隔符。
        }
        Ok(Self(bytes))
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// 归一后的组件切片(根返回空表)。
    pub fn components(&self) -> Vec<&[u8]> {
        if self.0.is_empty() {
            Vec::new()
        } else {
            self.0.split(|&b| b == b'/').collect()
        }
    }

    /// 父路径。根没有父(返回 `None`);顶层组件的父是根。
    pub fn parent(&self) -> Option<Self> {
        if self.0.is_empty() {
            return None;
        }
        match self.0.iter().rposition(|&b| b == b'/') {
            Some(i) => Some(Self(self.0[..i].to_vec())),
            None => Some(Self::root()),
        }
    }

    /// 最后一个组件(根返回 `None`)。
    pub fn file_name(&self) -> Option<&[u8]> {
        if self.0.is_empty() {
            return None;
        }
        match self.0.iter().rposition(|&b| b == b'/') {
            Some(i) => Some(&self.0[i + 1..]),
            None => Some(&self.0[..]),
        }
    }

    /// 诊断/测试用的可读形式(非 UTF-8 字节按替换符显示)。
    pub fn display(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

/// 把原始路径逐字节切成组件。空组件(前导/重复/尾随分隔符)被折叠。
///
/// `codec` 只保留在签名里(调用面稳定);切分本身**不查码表**——官方
/// 对路径按字节处理,见模块文档。
pub fn split_components(raw: &[u8], _codec: Codec) -> Result<Vec<Vec<u8>>, Diag> {
    let mut out = Vec::new();
    let mut current = Vec::new();
    for &b in raw {
        if b == 0 {
            return Err(path_error(raw, "NUL byte in lookup key"));
        }
        if b == b'\\' || b == b'/' {
            flush_component(&mut out, &mut current, raw)?;
            continue;
        }
        current.push(b);
    }
    flush_component(&mut out, &mut current, raw)?;
    Ok(out)
}

fn flush_component(
    out: &mut Vec<Vec<u8>>,
    current: &mut Vec<u8>,
    raw: &[u8],
) -> Result<(), Diag> {
    if current.is_empty() {
        return Ok(());
    }
    let component = std::mem::take(current);
    if component == b"." {
        // 当前目录:词法上不改变路径。
        return Ok(());
    }
    if component == b".." {
        // 父目录:弹出上一个组件;栈空 ⇒ 已经越过挂载根。
        if out.pop().is_none() {
            return Err(path_error(
                raw,
                "`..` escapes the mount root after lexical normalization",
            ));
        }
        return Ok(());
    }
    out.push(component);
    Ok(())
}

/// 单个组件的归一: 多字节整对跳过,其余 ASCII A–Z 折叠。
///
/// **切分不查码表**(见 [`split_components`]),但大小写折叠仍按码表跳
/// 双字节:GBK 的 `D5 5A`(「語」)尾字节是 ASCII `Z`,整对语义下不能折成
/// `z`,否则会与另一个尾字节为 `7A` 的不同字符撞键。条目名与查询两侧
/// 用同一码表,折叠结果自洽。
pub fn normalize_component(raw: &[u8], codec: Codec) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b >= 0x80 && codec.is_lead(b) && i + 1 < raw.len() {
            out.push(b);
            out.push(raw[i + 1]);
            i += 2;
        } else {
            out.push(b.to_ascii_lowercase());
            i += 1;
        }
    }
    out
}

fn path_error(raw: &[u8], detail: &str) -> Diag {
    Diag::recoverable(code::vfs::PATH, Boundary::Data)
        .at_data(raw.to_vec(), 0)
        .with_detail(detail.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_separators_and_ascii_case() {
        let key = LookupKey::new(br"CG\Ev/A.PNG", Codec::Cp932).unwrap();
        assert_eq!(key.as_bytes(), b"cg/ev/a.png");
        assert_eq!(key.components().len(), 3);
    }

    #[test]
    fn collapses_repeated_and_edge_separators() {
        let key = LookupKey::new(b"/a//b/", Codec::Cp932).unwrap();
        assert_eq!(key.as_bytes(), b"a/b");
    }

    #[test]
    fn empty_path_is_root() {
        assert!(LookupKey::new(b"", Codec::Cp932).unwrap().is_root());
        assert!(LookupKey::new(b"///", Codec::Cp932).unwrap().is_root());
    }

    #[test]
    fn byte_wise_separator_unification_matches_across_slash_styles() {
        // 官方按字节统一分隔符:多字节字符尾字节恰好是 0x5C 时,它与
        // 分隔符在字节层不可区分,两侧(条目名 `\` / 查询 `/`)必须归一到
        // 同一键。旧实现按码表跳双字节,把 0x5C 留在组件里、把 `/` 吞掉,
        // 导致 GBK 包名 + 前斜线查询全部 miss(见模块文档)。
        let entry = LookupKey::new(&[0x83, 0x5c, 0x41], Codec::Cp932).unwrap();
        let query = LookupKey::new(&[0x83, 0x2f, 0x41], Codec::Cp932).unwrap();
        assert_eq!(entry.as_bytes(), query.as_bytes());
        assert_eq!(entry.as_bytes(), &[0x83, b'/', b'a']);
        assert_eq!(entry.components().len(), 2);
    }

    #[test]
    fn gbk_pack_name_with_forward_slashes_matches_backslash_entry() {
        // <v555-patches> 真实形态:cgsysf\<GBK「更纱黑体」>\38\fnt_s38_n18.webp
        // 条目名用反斜杠,脚本用前斜线拼路径;两侧必须同一键。
        let font = [0xb8u8, 0xfc, 0xc9, 0xb4, 0xba, 0xda, 0xcc, 0xe5];
        let mut entry = b"cgsysf\\".to_vec();
        entry.extend_from_slice(&font);
        entry.extend_from_slice(b"\\38\\fnt_s38_n18.webp");
        let mut query = b"cgsysf/".to_vec();
        query.extend_from_slice(&font);
        query.extend_from_slice(b"/38/fnt_s38_n18.webp");
        let entry = LookupKey::new(&entry, Codec::Cp932).unwrap();
        let query_key = LookupKey::new(&query, Codec::Cp932).unwrap();
        assert_eq!(entry.as_bytes(), query_key.as_bytes());
        // 同一路径换成 GBK 码表也不改变结果(归一与码表无关)。
        let gbk = LookupKey::new(&query, Codec::Gbk).unwrap();
        assert_eq!(entry.as_bytes(), gbk.as_bytes());
    }

    #[test]
    fn cp932_halfwidth_kana_does_not_swallow_next_byte() {
        let key = LookupKey::new(&[0xb1, 0x41], Codec::Cp932).unwrap();
        assert_eq!(key.as_bytes(), &[0xb1, 0x61]);
    }

    #[test]
    fn normalizes_dot_components() {
        let key = LookupKey::new(b"a/./b", Codec::Cp932).unwrap();
        assert_eq!(key.as_bytes(), b"a/b");
        let key = LookupKey::new(br"a\.\b", Codec::Cp932).unwrap();
        assert_eq!(key.as_bytes(), b"a/b");
    }

    #[test]
    fn normalizes_parent_components() {
        assert_eq!(
            LookupKey::new(b"a/../b", Codec::Cp932).unwrap().as_bytes(),
            b"b"
        );
        assert_eq!(
            LookupKey::new(b"cgsys/../system/window/windowbg.png", Codec::Cp932)
                .unwrap()
                .as_bytes(),
            b"system/window/windowbg.png"
        );
        assert_eq!(
            LookupKey::new(b"a/b/../../c", Codec::Cp932)
                .unwrap()
                .as_bytes(),
            b"c"
        );
        // 归一结果可以正好是挂载根。
        assert!(LookupKey::new(b"a/..", Codec::Cp932).unwrap().is_root());
    }

    #[test]
    fn rejects_parent_escape_after_normalization() {
        assert!(LookupKey::new(b"../a", Codec::Cp932).is_err());
        assert!(LookupKey::new(b"a/../../b", Codec::Cp932).is_err());
        assert!(LookupKey::new(b"..", Codec::Cp932).is_err());
    }

    #[test]
    fn rejects_nul() {
        assert!(LookupKey::new(b"a\0b", Codec::Cp932).is_err());
    }

    #[test]
    fn parent_and_file_name() {
        let key = LookupKey::new(b"a/b/c.bin", Codec::Cp932).unwrap();
        assert_eq!(key.file_name(), Some(b"c.bin".as_slice()));
        assert_eq!(key.parent().unwrap().as_bytes(), b"a/b");
        assert_eq!(key.parent().unwrap().parent().unwrap().as_bytes(), b"a");
        assert!(key
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .is_root());
        assert!(LookupKey::root().parent().is_none());
    }
}
