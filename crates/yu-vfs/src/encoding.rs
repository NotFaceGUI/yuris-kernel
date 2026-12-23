//! 文本编码检测兼容薄层。
//!
//! 唯一实现已归位到 [`yu_format::codec::text_encoding`]
//! (字节级结构扫描 + 固定候选顺序 + 确定性裁决);本模块只做 re-export,
//! 保持 `yu_vfs::encoding::*` / `yu_vfs::detect_encoding` 既有 API 不变。

pub use yu_format::codec::text_encoding::*;
