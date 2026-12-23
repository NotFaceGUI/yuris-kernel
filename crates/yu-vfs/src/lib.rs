//! `yu-vfs` · 数据源抽象与路径归一。
//!
//! 契约见 `docs/architecture.md` §1 / 不变式 A1、A2、A5:
//! - 散盘目录、`.ypf` 封包、内存夹具在 [`DataSource`] 之上是同一个程序;
//! - 路径归一只在 [`LookupKey`] 构造时做一次(分隔符统一 + ASCII 折叠 + 多字节整对);
//! - 数据只读,写存档走独立 `SaveDir`(不在本 crate 范围)。
//!
//! 三种实现: [`MemSource`] / [`DirSource`] / [`YpfSource`],叠加用 [`Mount`]。
//!
//! `clippy::result_large_err` 在此显式放行: 错误类型是 `yu-log` 的 [`Diag`],
//! 结构化上下文(边界/位置/因果链)是契约的一部分,见 architecture §8。
#![allow(clippy::result_large_err)]

mod codec;
mod dir;
pub mod encoding;
mod key;
mod mem;
mod mount;
pub mod ypf;

pub use codec::Codec;
pub use dir::DirSource;
pub use encoding::{detect as detect_encoding, Decision as EncodingDecision, TextEncoding};
pub use key::{normalize_component, split_components, LookupKey};
pub use mem::{MemSource, SharedMem};
pub use mount::Mount;
pub use ypf::{
    ChecksumPolicy, YpfDialect, YpfEntryInfo, YpfHeader, YpfParseStats, YpfSource,
};

use std::collections::{BTreeMap, BTreeSet};
use yu_log::{code, Boundary, Diag};

/// 目录项种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    File,
    Dir,
}

impl EntryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            EntryKind::File => "file",
            EntryKind::Dir => "dir",
        }
    }
}

/// [`DataSource::list`] 的返回项。`name` 是最后一级组件的归一小写字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub kind: EntryKind,
    pub size: Option<u64>,
}

/// 只读数据源。
///
/// 各实现只做**精确匹配**: 输入必须是 [`LookupKey`]。归一在边界之外完成,
/// 避免同一路径在不同层被重复解释。
pub trait DataSource: Send {
    /// 按归一键读取完整字节。
    fn open(&self, path: &LookupKey) -> Result<Vec<u8>, Diag>;

    /// 只读前 `max` 字节(图像头探测:PNG/BMP/JPEG/GIF 的尺寸都在前 64 字节内)。
    ///
    /// 默认实现回退到 [`Self::open`] 再截断 —— 语义等价、字节相同,只是
    /// 仍然整读。承载封包/真实文件的实现应覆盖它:ERIS 的按钮贴图单张
    /// 几十~几百 KB,`CGINFO[SX/SY]` 逐层查询时整读是纯浪费
    /// (实测单次 275µs,单帧 110 次就吃掉 30ms)。
    fn open_prefix(&self, path: &LookupKey, max: usize) -> Result<Vec<u8>, Diag> {
        let mut bytes = self.open(path)?;
        bytes.truncate(max);
        Ok(bytes)
    }

    /// 按归一键判断存在性。
    fn exists(&self, path: &LookupKey) -> bool;

    /// 列出目录的直接子项(按名字排序)。`path` 指向文件时返回
    /// [`code::vfs::NOT_DIR`];不存在时返回 [`code::vfs::MISSING`]。
    fn list(&self, path: &LookupKey) -> Result<Vec<Entry>, Diag>;

    /// 诊断用的数据源名称。
    fn source_name(&self) -> &str;
}

pub(crate) fn missing(path: &LookupKey, source: &str) -> Diag {
    Diag::recoverable(code::vfs::MISSING, Boundary::Data)
        .at_data(path.as_bytes().to_vec(), 0)
        .with_detail(format!("{source}: entry not found"))
}

pub(crate) fn not_dir(path: &LookupKey, source: &str) -> Diag {
    Diag::recoverable(code::vfs::NOT_DIR, Boundary::Data)
        .at_data(path.as_bytes().to_vec(), 0)
        .with_detail(format!("{source}: path is a file"))
}

pub(crate) fn collision(
    path: &LookupKey,
    source: &str,
    detail: impl Into<String>,
) -> Diag {
    Diag::fatal(code::vfs::PATH_COLLISION, Boundary::Data)
        .at_data(path.as_bytes().to_vec(), 0)
        .with_detail(format!("{source}: {}", detail.into()))
}

/// 由文件/目录集合派生的确定性目录树。三种数据源共用,保证 `list` 语义一致。
#[derive(Default)]
pub(crate) struct DirTree {
    children: BTreeMap<LookupKey, BTreeMap<Vec<u8>, Entry>>,
    /// 每个目录里子项的**插入顺序**(= 数据源枚举顺序)。
    ///
    /// `Engine::list` 的调用方按官方语义把下标当 `FILENO` 落进存档
    /// (`_DROPFILE` → `es.SCENARIO.FILENO.GET` → `@1019`),所以枚举顺序
    /// 是存档兼容的一部分:官方用 YPF 包内条目序/文件系统序,不是字典序。
    /// 用 `BTreeMap` 排序会让同一个 FILENO 指向另一个剧本文件,读档直接
    /// 跳到别的场景(`save00004`:官方 `1019=136` = 包内第 136 条
    /// `0_op_0002.txt` 第 380 行;本内核排序表下标 136 是 `4_har_4003.txt`)。
    child_order: BTreeMap<LookupKey, Vec<Vec<u8>>>,
    dirs: BTreeSet<LookupKey>,
    files: BTreeSet<LookupKey>,
}

impl DirTree {
    pub(crate) fn new() -> Self {
        let mut tree = Self::default();
        tree.dirs.insert(LookupKey::root());
        tree
    }

    pub(crate) fn insert_dir(&mut self, path: &LookupKey) -> Result<(), Diag> {
        if path.is_root() || self.dirs.contains(path) {
            return Ok(());
        }
        if self.files.contains(path) {
            return Err(collision(
                path,
                "dir-tree",
                "same normalized path is both file and directory",
            ));
        }
        let parent = path.parent().unwrap_or_else(LookupKey::root);
        self.insert_dir(&parent)?;
        let name = path
            .file_name()
            .map(|n| n.to_vec())
            .ok_or_else(|| collision(path, "dir-tree", "directory has no name"))?;
        self.dirs.insert(path.clone());
        let fresh = self
            .children
            .entry(parent.clone())
            .or_default()
            .insert(name.clone(), Entry {
                name: name.clone(),
                kind: EntryKind::Dir,
                size: None,
            })
            .is_none();
        if fresh {
            Self::push_child_order(&mut self.child_order, parent, name);
        }
        Ok(())
    }

    pub(crate) fn insert_file(&mut self, path: &LookupKey, size: u64) -> Result<(), Diag> {
        if self.dirs.contains(path) && !path.is_root() {
            return Err(collision(
                path,
                "dir-tree",
                "same normalized path is both file and directory",
            ));
        }
        let parent = path.parent().unwrap_or_else(LookupKey::root);
        // `insert_dir` 自身递归补全缺失祖先(root→…→parent),这里不再
        // 先收集 ancestors 再逐个插入:那会为同一条路径重复构造/克隆
        // 数万次键(12k 条包)。
        self.insert_dir(&parent)?;
        let name = path
            .file_name()
            .map(|n| n.to_vec())
            .ok_or_else(|| collision(path, "dir-tree", "file has no name"))?;
        self.files.insert(path.clone());
        let fresh = self
            .children
            .entry(parent.clone())
            .or_default()
            .insert(name.clone(), Entry {
                name: name.clone(),
                kind: EntryKind::File,
                size: Some(size),
            })
            .is_none();
        if fresh {
            Self::push_child_order(&mut self.child_order, parent, name);
        }
        Ok(())
    }

    /// 首次插入子项时记录枚举顺序(重复名由 `insert` 返回值判定:后挂的包
    /// 覆写同名文件时官方枚举仍只出现一次、位置不变;避免逐条线性查重,
    /// 大封包同目录上万条目时旧实现为 O(n²))。
    fn push_child_order(
        order: &mut BTreeMap<LookupKey, Vec<Vec<u8>>>,
        parent: LookupKey,
        name: Vec<u8>,
    ) {
        order.entry(parent).or_default().push(name);
    }

    /// 按**数据源枚举顺序**列出子项(不是字典序;见 `child_order` 注释)。
    pub(crate) fn list(&self, path: &LookupKey, source: &str) -> Result<Vec<Entry>, Diag> {
        if self.files.contains(path) {
            return Err(not_dir(path, source));
        }
        if !self.dirs.contains(path) {
            return Err(missing(path, source));
        }
        let Some(children) = self.children.get(path) else {
            return Ok(Vec::new());
        };
        let Some(order) = self.child_order.get(path) else {
            return Ok(children.values().cloned().collect());
        };
        Ok(order
            .iter()
            .filter_map(|name| children.get(name).cloned())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 枚举顺序 = 插入(数据源)顺序,**不是**字典序。
    ///
    /// 官方把 `_DROPFILE` 的下标当 `FILENO` 写进存档;排序会让同一个
    /// FILENO 指向另一个剧本文件(见 `child_order` 注释与
    /// `<v555-patches>` `save00004` 的 `1019=136`)。
    #[test]
    fn dir_tree_lists_children_in_insertion_order() {
        let mut tree = DirTree::new();
        let b = LookupKey::new(b"b.txt", Codec::Cp932).unwrap();
        let a = LookupKey::new(b"a.txt", Codec::Cp932).unwrap();
        let sub = LookupKey::new(b"sub/c.bin", Codec::Cp932).unwrap();
        tree.insert_file(&b, 2).unwrap();
        tree.insert_file(&a, 1).unwrap();
        tree.insert_file(&sub, 3).unwrap();
        let root = tree.list(&LookupKey::root(), "test").unwrap();
        let names: Vec<&[u8]> = root.iter().map(|e| e.name.as_slice()).collect();
        assert_eq!(names, vec![b"b.txt".as_slice(), b"a.txt", b"sub"]);
        // 同名重复插入(后挂包覆写)不改变位置,只更新内容。
        tree.insert_file(&b, 9).unwrap();
        let root = tree.list(&LookupKey::root(), "test").unwrap();
        let names: Vec<&[u8]> = root.iter().map(|e| e.name.as_slice()).collect();
        assert_eq!(names, vec![b"b.txt".as_slice(), b"a.txt", b"sub"]);
        assert_eq!(root[0].size, Some(9));
        let inner = tree
            .list(&LookupKey::new(b"sub", Codec::Cp932).unwrap(), "test")
            .unwrap();
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].size, Some(3));
    }

    #[test]
    fn dir_tree_reports_file_and_missing() {
        let mut tree = DirTree::new();
        let a = LookupKey::new(b"a.txt", Codec::Cp932).unwrap();
        tree.insert_file(&a, 1).unwrap();
        assert_eq!(
            tree.list(&a, "test").unwrap_err().code,
            code::vfs::NOT_DIR
        );
        let missing_key = LookupKey::new(b"nope", Codec::Cp932).unwrap();
        assert_eq!(
            tree.list(&missing_key, "test").unwrap_err().code,
            code::vfs::MISSING
        );
    }

    #[test]
    fn dir_tree_rejects_file_dir_collision() {
        let mut tree = DirTree::new();
        let a = LookupKey::new(b"a", Codec::Cp932).unwrap();
        let ab = LookupKey::new(b"a/b", Codec::Cp932).unwrap();
        tree.insert_file(&a, 1).unwrap();
        assert_eq!(
            tree.insert_file(&ab, 2).unwrap_err().code,
            code::vfs::PATH_COLLISION
        );
    }
}
