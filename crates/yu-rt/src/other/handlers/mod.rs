//! 独立运行面的命令拦截分派(按命令名;语义形态由 `SemanticProfile` 给出)。

pub(crate) mod product;
pub(crate) mod text;

use crate::code;
use crate::diag;
use crate::event::{ArgValue, Domain};
use crate::expr::LValue;
use crate::task::StepOutcome;
use crate::value::{ElemType, Value, VarRef, VarSpace};
use crate::vm::{Cmd, ExecState, Vm, VmError};
use yu_log::Boundary;
