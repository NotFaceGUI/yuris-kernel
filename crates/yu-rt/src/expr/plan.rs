//! 预编译表达式计划(Plan/IR 的窗口级投影)。
//!
//! 把 `fill_cmd` 已解码的表达式字节码收成不可变树,执行期不再逐条匹配
//! opcode/压栈;对畸形、未知操作码或超出深度/指令预算的窗口返回 `None`,
//! 调用方回退 [`Evaluator`](super::Evaluator),诊断与语义保持完全一致。
//!
//! 计划是脚本字节的**派生缓存**,不改变脚本/存档格式,也不假设任何具体
//! 游戏或版本:变量空间、数组下标、字符串 codec、整数/浮点求值 flavor
//! 都沿用通用求值路径的判定。

use yu_format::Codec;
use yu_log::{Boundary, Diag};

use crate::code;
use crate::diag;
use crate::value::{Value, VarRef};
use super::{
    binary, binary_int, decode_string_literal_with, int_const, int_of, read_i64, var_of, RawInstr,
    VarAccess,
};

/// 单条窗口预编译的指令数上限。正常脚本表达式远小于此;超大窗口回退
/// 通用栈机,避免为少数异常窗口付出编译/内存成本。
const MAX_PLAN_INSTRS: usize = 4096;
/// 表达式树求值递归深度上限(防止深链导致宿主栈溢出;超出交回通用栈机)。
const MAX_PLAN_DEPTH: u16 = 96;

/// 已预编译的值表达式计划。
#[derive(Clone, Debug)]
pub struct ExprPlan {
    nodes: Vec<PlanNode>,
    root: u32,
}

#[derive(Clone, Debug)]
enum PlanNode {
    ConstInt(i64),
    ConstFloat(f64),
    ConstStr(Box<[u8]>),
    /// `0x48` 取值(数组无下标读 0 号元素)。
    VarRead(VarRef),
    /// `0x56/0x76` 引用槽(仅编译期存在,用于 `0x29` 数组基址)。
    Ref(VarRef),
    /// 引用被当作普通值参与运算时的读取(不做整数模式的 Float→Int)。
    RefRead(VarRef),
    ArrayGet {
        var: VarRef,
        indices: Box<[u32]>,
    },
    /// 单常量下标的数组取值。
    ArrayGetConst { var: VarRef, index: i64 },
    /// 单标量变量下标的数组取值(保持 `0x48` 的整数模式 Float→Int 语义)。
    ArrayGetVar { var: VarRef, index_var: VarRef },
    Neg(u32),
    Binary {
        op: u8,
        lhs: u32,
        rhs: u32,
    },
    /// 两个叶子操作数的二元运算,免去递归求值。
    BinaryAtoms {
        op: u8,
        lhs: PlanAtom,
        rhs: PlanAtom,
    },
    CastInt(u32),
    CastStr(u32),
}

#[derive(Clone, Debug)]
enum PlanAtom {
    Const(i64),
    VarRead(VarRef),
    RefRead(VarRef),
}

fn node_atom(nodes: &[PlanNode], id: u32) -> Option<PlanAtom> {
    match &nodes[id as usize] {
        PlanNode::ConstInt(v) => Some(PlanAtom::Const(*v)),
        PlanNode::VarRead(v) => Some(PlanAtom::VarRead(*v)),
        PlanNode::RefRead(v) => Some(PlanAtom::RefRead(*v)),
        _ => None,
    }
}

struct Builder {
    nodes: Vec<PlanNode>,
    depths: Vec<u16>,
    stack: Vec<u32>,
}

impl Builder {
    fn new(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            depths: Vec::with_capacity(capacity),
            stack: Vec::with_capacity(8),
        }
    }

    fn push(&mut self, node: PlanNode, depth: u16) -> Option<u32> {
        if depth > MAX_PLAN_DEPTH {
            return None;
        }
        let id = u32::try_from(self.nodes.len()).ok()?;
        self.nodes.push(node);
        self.depths.push(depth);
        Some(id)
    }

    fn push_leaf(&mut self, node: PlanNode) -> Option<u32> {
        let id = self.push(node, 1)?;
        self.stack.push(id);
        Some(id)
    }

    fn as_value(&mut self, id: u32) -> Option<u32> {
        let PlanNode::Ref(var) = self.nodes[id as usize] else {
            return Some(id);
        };
        let id = self.push(PlanNode::RefRead(var), 1)?;
        Some(id)
    }

    fn pop_value(&mut self) -> Option<(u32, u16)> {
        let id = self.stack.pop()?;
        let id = self.as_value(id)?;
        Some((id, self.depths[id as usize]))
    }
}

/// 把已解码的表达式窗口编译为 [`ExprPlan`];任何不支持形态返回 `None`。
#[must_use]
pub fn compile_expr_plan(instrs: &[RawInstr], codec: Codec) -> Option<ExprPlan> {
    if instrs.is_empty() || instrs.len() > MAX_PLAN_INSTRS {
        return None;
    }
    let mut b = Builder::new(instrs.len());
    for ins in instrs {
        match ins.op {
            0x42 | 0x57 | 0x49 | 0x4c => {
                let v = int_const(ins)?;
                b.push_leaf(PlanNode::ConstInt(v))?;
            }
            0x46 => {
                if ins.payload.len() != 8 {
                    return None;
                }
                let v = f64::from_bits(read_i64(&ins.payload).ok()? as u64);
                b.push_leaf(PlanNode::ConstFloat(v))?;
            }
            0x4d => {
                let bytes = decode_string_literal_with(&ins.payload, codec).ok()?;
                b.push_leaf(PlanNode::ConstStr(bytes.into_boxed_slice()))?;
            }
            0x48 => {
                let var = var_of(ins)?;
                b.push_leaf(PlanNode::VarRead(var))?;
            }
            0x56 | 0x76 => {
                let var = var_of(ins)?;
                b.push_leaf(PlanNode::Ref(var))?;
            }
            0x29 => {
                let at = b
                    .stack
                    .iter()
                    .rposition(|&id| matches!(b.nodes[id as usize], PlanNode::Ref(_)))?;
                let var = match b.nodes[b.stack[at] as usize] {
                    PlanNode::Ref(v) => v,
                    _ => unreachable!("rposition 命中 Ref"),
                };
                let mut indices = Vec::with_capacity(b.stack.len().saturating_sub(at + 1));
                let mut depth = 1u16;
                for &id in &b.stack[at + 1..] {
                    if matches!(b.nodes[id as usize], PlanNode::Ref(_)) {
                        // 通用路径对「下标表混入引用」有专门诊断,交回通用路径。
                        return None;
                    }
                    depth = depth.max(b.depths[id as usize].saturating_add(1));
                    indices.push(id);
                }
                b.stack.truncate(at);
                let node = if let [idx] = indices.as_slice() {
                    match &b.nodes[*idx as usize] {
                        PlanNode::ConstInt(v) => PlanNode::ArrayGetConst {
                            var,
                            index: *v,
                        },
                        PlanNode::VarRead(index_var) => PlanNode::ArrayGetVar {
                            var,
                            index_var: *index_var,
                        },
                        _ => PlanNode::ArrayGet {
                            var,
                            indices: indices.into_boxed_slice(),
                        },
                    }
                } else {
                    PlanNode::ArrayGet {
                        var,
                        indices: indices.into_boxed_slice(),
                    }
                };
                let id = b.push(node, depth)?;
                b.stack.push(id);
            }
            0x2c => {}
            0x21 | 0x25 | 0x26 | 0x2a | 0x2b | 0x2d | 0x2f | 0x3c | 0x3d | 0x3e | 0x41
            | 0x4f | 0x53 | 0x5a | 0x5e | 0x7c => {
                let (rhs, rd) = b.pop_value()?;
                let (lhs, ld) = b.pop_value()?;
                let depth = rd.max(ld).saturating_add(1);
                let node = match (node_atom(&b.nodes, lhs), node_atom(&b.nodes, rhs)) {
                    (Some(lhs), Some(rhs)) => PlanNode::BinaryAtoms {
                        op: ins.op,
                        lhs,
                        rhs,
                    },
                    _ => PlanNode::Binary {
                        op: ins.op,
                        lhs,
                        rhs,
                    },
                };
                let id = b.push(node, depth)?;
                b.stack.push(id);
            }
            0x52 | 0x69 | 0x73 => {
                let (inner, d) = b.pop_value()?;
                let depth = d.saturating_add(1);
                let node = match ins.op {
                    0x52 => PlanNode::Neg(inner),
                    0x69 => PlanNode::CastInt(inner),
                    _ => PlanNode::CastStr(inner),
                };
                let id = b.push(node, depth)?;
                b.stack.push(id);
            }
            _ => return None,
        }
    }
    if b.stack.len() != 1 {
        return None;
    }
    let root = b.stack[0];
    if matches!(b.nodes[root as usize], PlanNode::Ref(_)) {
        return None;
    }
    Some(ExprPlan {
        nodes: b.nodes,
        root,
    })
}

#[inline]
fn eval_var_read<A: VarAccess + ?Sized>(
    access: &mut A,
    var: VarRef,
    int_flavor: bool,
) -> Result<Value, Diag> {
    match access.read_scalar_int(var)? {
        Some(v) => Ok(Value::Int(v)),
        None => {
            let v = access.read(var, &[])?;
            if int_flavor {
                if let Value::Float(f) = v {
                    return Ok(Value::Int(f as i64));
                }
            }
            Ok(v)
        }
    }
}

#[inline]
fn eval_ref_read<A: VarAccess + ?Sized>(access: &mut A, var: VarRef) -> Result<Value, Diag> {
    match access.read_scalar_int(var)? {
        Some(v) => Ok(Value::Int(v)),
        None => access.read(var, &[]),
    }
}

#[inline]
fn eval_atom<A: VarAccess + ?Sized>(
    access: &mut A,
    atom: &PlanAtom,
    int_flavor: bool,
) -> Result<Value, Diag> {
    match atom {
        PlanAtom::Const(v) => Ok(Value::Int(*v)),
        PlanAtom::VarRead(var) => eval_var_read(access, *var, int_flavor),
        PlanAtom::RefRead(var) => eval_ref_read(access, *var),
    }
}

#[inline]
fn eval_array_get_var<A: VarAccess + ?Sized>(
    access: &mut A,
    var: VarRef,
    index_var: VarRef,
    int_flavor: bool,
) -> Result<Value, Diag> {
    let v = eval_var_read(access, index_var, int_flavor)?;
    match v {
        Value::Int(index) => access.read(var, &[index]),
        Value::Float(f) if int_flavor => access.read(var, &[f as i64]),
        other => Err(diag::fatal(
            code::rt::VAR_TYPE,
            Boundary::Script,
            format!("数组下标必须是整数,得到 {}", other.type_name()),
        )),
    }
}

#[inline]
fn eval_node<A: VarAccess + ?Sized>(
    access: &mut A,
    nodes: &[PlanNode],
    id: u32,
    int_flavor: bool,
) -> Result<Value, Diag> {
    match &nodes[id as usize] {
        PlanNode::ConstInt(v) => Ok(Value::Int(*v)),
        PlanNode::ConstFloat(f) => Ok(if int_flavor {
            Value::Int(*f as i64)
        } else {
            Value::Float(*f)
        }),
        PlanNode::ConstStr(s) => Ok(Value::Str(s.to_vec())),
        PlanNode::VarRead(var) => eval_var_read(access, *var, int_flavor),
        PlanNode::RefRead(var) => eval_ref_read(access, *var),
        PlanNode::Ref(_) => unreachable!("编译期已消解 Ref"),
        PlanNode::ArrayGet { var, indices } => {
            // 先按字节码顺序求值全部下标,再统一校验类型,保持通用栈机的
            // 错误优先级(后面的下标表达式出错优先于前面下标的类型错误)。
            let mut raw: smallvec::SmallVec<[Value; 4]> =
                smallvec::SmallVec::with_capacity(indices.len());
            for &idx in indices.iter() {
                raw.push(eval_node(access, nodes, idx, int_flavor)?);
            }
            let mut ivals: smallvec::SmallVec<[i64; 4]> =
                smallvec::SmallVec::with_capacity(raw.len());
            for v in raw {
                match v {
                    Value::Int(n) => ivals.push(n),
                    Value::Float(f) if int_flavor => ivals.push(f as i64),
                    other => {
                        return Err(diag::fatal(
                            code::rt::VAR_TYPE,
                            Boundary::Script,
                            format!("数组下标必须是整数,得到 {}", other.type_name()),
                        ))
                    }
                }
            }
            access.read(*var, &ivals)
        }
        PlanNode::ArrayGetConst { var, index } => access.read(*var, &[*index]),
        PlanNode::ArrayGetVar {
            var,
            index_var,
        } => eval_array_get_var(access, *var, *index_var, int_flavor),
        PlanNode::Neg(inner) => {
            let v = eval_node(access, nodes, *inner, int_flavor)?;
            if int_flavor {
                let n = int_of(&v).ok_or_else(|| {
                    diag::fatal(
                        code::rt::VAR_TYPE,
                        Boundary::Script,
                        format!("一元 - 需要数值,得到 {}", v.type_name()),
                    )
                })?;
                Ok(Value::Int(n.wrapping_neg()))
            } else {
                v.neg()
            }
        }
        PlanNode::Binary { op, lhs, rhs } => {
            let a = eval_node(access, nodes, *lhs, int_flavor)?;
            let b = eval_node(access, nodes, *rhs, int_flavor)?;
            if int_flavor {
                binary_int(*op, &a, &b)
            } else {
                binary(*op, &a, &b)
            }
        }
        PlanNode::BinaryAtoms { op, lhs, rhs } => {
            let a = eval_atom(access, lhs, int_flavor)?;
            let b = eval_atom(access, rhs, int_flavor)?;
            if int_flavor {
                binary_int(*op, &a, &b)
            } else {
                binary(*op, &a, &b)
            }
        }
        PlanNode::CastInt(inner) => {
            let v = eval_node(access, nodes, *inner, int_flavor)?;
            v.cast_to_int()
        }
        PlanNode::CastStr(inner) => {
            let v = eval_node(access, nodes, *inner, int_flavor)?;
            v.cast_to_str()
        }
    }
}

/// 执行预编译表达式计划(语义与通用 `Evaluator` 窗口求值一致)。
#[inline]
pub fn eval_expr_plan<A: VarAccess + ?Sized>(
    access: &mut A,
    plan: &ExprPlan,
    int_flavor: bool,
) -> Result<Value, Diag> {
    match &plan.nodes[plan.root as usize] {
        PlanNode::ConstInt(v) => Ok(Value::Int(*v)),
        PlanNode::ConstFloat(f) => Ok(if int_flavor {
            Value::Int(*f as i64)
        } else {
            Value::Float(*f)
        }),
        PlanNode::VarRead(var) => eval_var_read(access, *var, int_flavor),
        PlanNode::RefRead(var) => eval_ref_read(access, *var),
        PlanNode::ArrayGetConst { var, index } => access.read(*var, &[*index]),
        PlanNode::ArrayGetVar {
            var,
            index_var,
        } => eval_array_get_var(access, *var, *index_var, int_flavor),
        PlanNode::BinaryAtoms { op, lhs, rhs } => {
            let a = eval_atom(access, lhs, int_flavor)?;
            let b = eval_atom(access, rhs, int_flavor)?;
            if int_flavor {
                binary_int(*op, &a, &b)
            } else {
                binary(*op, &a, &b)
            }
        }
        _ => eval_node(access, &plan.nodes, plan.root, int_flavor),
    }
}
