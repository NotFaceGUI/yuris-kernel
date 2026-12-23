//! 槽号 → 参数名解析。
//!
//! 铁律:图形域**不得按槽号硬编码**。槽号来自 `VmEvent::DomainCall.args[].slot`,
//! 名字一律查工程 `ysc.ybn`(`yu_rt::tables::YscmTable`,解析自 `yu_format::yscm`)。
//! 跨版本游戏换表即换语义(A5)。

use std::rc::Rc;
use std::sync::Arc;

use crate::error;
use yu_rt::event::ArgValue;
use yu_rt::tables::{ParamDecl, YscmTable};

/// 工程命令表投影(只读)。
#[derive(Clone, Debug)]
pub struct ParamTable {
    /// 与 `TableSet` 共享同一只读 `YscmTable`(不整表克隆)。
    inner: Arc<YscmTable>,
    /// 按命令序号预生成的参数名表(空名已在生成期过滤为 `None`)。
    ///
    /// `CG`/`CGACT`/`CGEND` 在场景构建帧可达 4 万次,每次要把每个参数名
    /// 交给域状态机。旧写法 `name.map(str::to_string)` 每个参数一次堆分配
    /// (实测 41281 次 `CG` × 12 个参数 ≈ 15ms/帧,占 `CG` 单价的 44%)。
    /// 预生成后每次只 bump 引用计数,零分配。
    names: Vec<Vec<Option<Rc<str>>>>,
}

impl ParamTable {
    pub fn new(inner: YscmTable) -> Self {
        Self::from_shared(Arc::new(inner))
    }

    fn from_shared(inner: Arc<YscmTable>) -> Self {
        let mut names = Vec::with_capacity(inner.len());
        for i in 0..inner.len() {
            let row = u8::try_from(i)
                .ok()
                .and_then(|i| inner.command(i))
                .map(|cmd| {
                    cmd.params
                        .iter()
                        .map(|p| {
                            // 与 `param_name` 同口径:空名视为「该槽无声明」。
                            (!p.name.is_empty()).then(|| Rc::from(p.name.as_str()))
                        })
                        .collect()
                })
                // 良性:命令不在表内 ⇒ 空参数名表(与 `param_name` 返回 None 同口径)。
                .unwrap_or_default();
            names.push(row);
        }
        Self { inner, names }
    }

    pub fn from_tables(tables: &yu_rt::TableSet) -> Self {
        Self::from_shared(Arc::clone(&tables.boot.yscm))
    }

    pub fn inner(&self) -> &YscmTable {
        &self.inner
    }

    /// 该命令的参数名表(`None` = 命令不在表内)。
    ///
    /// 与 [`Self::param_name`] 同口径:空名/槽号越界的条目为 `None`。
    #[must_use]
    pub fn names_for(&self, command: &str) -> Option<&[Option<Rc<str>>]> {
        let index = self.inner.index_of(command)?;
        self.names.get(index).map(Vec::as_slice)
    }

    pub fn known(&self, command: &str) -> bool {
        self.inner.index_of(command).is_some()
    }

    pub fn params(&self, command: &str) -> Option<&[ParamDecl]> {
        self.inner
            .index_of(command)
            .and_then(|i| u8::try_from(i).ok())
            .and_then(|i| self.inner.command(i))
            .map(|c| c.params.as_slice())
    }

    /// 槽号 → 参数名。槽号越界/命令不在表里/表内名字为空 = `None`。
    pub fn param_name(&self, command: &str, slot: u8) -> Option<&str> {
        self.params(command)?
            .get(usize::from(slot))
            .map(|p| p.name.as_str())
            .filter(|n| !n.is_empty())
    }

    /// 把事件参数解析成 `(参数名, 槽号, 值)`。名字缺失时保留槽号与 `None`,
    /// 由调用方产出 `gfx.arg.missing` 诊断(不静默猜)。
    pub fn resolve<'a>(
        &'a self,
        command: &str,
        args: &'a [ArgValue],
    ) -> impl Iterator<Item = ResolvedArg<'a>> + 'a {
        // 名字表只查一次(旧实现每参数一次 `index_of` 哈希查找 + 一个 Vec)。
        let names = self.names_for(command);
        args.iter().map(move |a| ResolvedArg {
            name: names.and_then(|n| n.get(usize::from(a.slot)).and_then(|x| x.as_deref())),
            slot: a.slot,
            value: &a.value,
            offset: a.offset,
        })
    }

    /// 命令表自身健全性检查:必需图形命令必须存在。
    ///
    /// `CG/CGACT/CGEND` 是 `GfxState` 的状态生产入口;缺任一条就说明拿错了
    /// 工程表(或表不完整),必须 fail-fast,而不是运行期逐条静默跳过。
    /// 参数名可以为空:0.495 ERIS 的 `PLUG` 等命令存在空参数槽(引擎表原样),
    /// 这类槽在解析时按“名字缺失”处理,不拒绝整张表。
    ///
    /// **opcode 0 的命令名允许为空**:v474 商业 `ysc.ybn` 的 opcode 0 是
    /// 空名/0 参数的占位槽(引擎 `FUN_00451f24` 直接从 `+0x10` 读 NUL 名、
    /// argc=0,然后正常继续到 `CDDA`);按空名拒绝会误杀整张旧表。其它
    /// 位置的空名仍按表损坏拒绝(fail-fast),不把校验整体删掉。
    pub fn validate(&self) -> Result<(), yu_log::Diag> {
        for required in ["CG", "CGACT", "CGEND"] {
            if !self.known(required) {
                return Err(error::fatal(
                    error::code::TABLE_MISSING,
                    format!("ysc.ybn 缺少图形域必需命令 `{required}`"),
                ));
            }
        }
        for i in 0..self.inner.len() {
            let Some(cmd) = u8::try_from(i).ok().and_then(|i| self.inner.command(i)) else {
                continue;
            };
            if cmd.name.is_empty() && i != 0 {
                return Err(error::fatal(
                    error::code::TABLE_MISSING,
                    format!("ysc.ybn: 命令 {i} 名字为空(仅 opcode 0 占位槽允许)"),
                ));
            }
        }
        Ok(())
    }
}

/// 解析后的一个参数。
#[derive(Clone, Copy, Debug)]
pub struct ResolvedArg<'a> {
    /// 工程 ysc 表里的参数名;`None` = 槽号越界。
    pub name: Option<&'a str>,
    pub slot: u8,
    pub value: &'a yu_rt::value::Value,
    /// YSCM 参数种类 2(`NumericOffset`,源写法 `X+=`)。只表示数据编码,
    /// **不改变算术语义**(见 `yu_rt::event::ArgValue::offset`)。
    pub offset: bool,
}
