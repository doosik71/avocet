//! `std.fs` / `std.path` / `std.time` code generation (Week 50), shared by the JIT and AOT.
//!
//! File and path functions call `avocet_rt::sys` through `CORE_FNS`; the runtime returns ready
//! `Result<T, str>` / `str?` boxes. `std.time.Duration` and `Instant` are plain `i64`
//! nanosecond counts, so constructors, conversions and `Instant` arithmetic are inline
//! integer instructions; only the clock, `sleep` and `to_str` call the runtime.

use avocet_hir::Ty;
use avocet_mir::{MirCallArg, MirExpr};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{FuncRef, InstBuilder, Value, types};
use cranelift_frontend::FunctionBuilder;

use super::FnTranslator;
use super::jit_ownership::SysOp;

const DURATION: &str = "std.time.Duration";
const INSTANT: &str = "std.time.Instant";
const NANOS_PER_SEC: i64 = 1_000_000_000;

fn named(ty: &Ty) -> Option<&str> {
    match ty {
        Ty::Named { name, .. } => Some(name),
        _ => None,
    }
}

/// The native CFG lowering of `op` on `vals`, matching the tree translator below. `runtime`
/// is the imported function of [`SysOp::symbol`].
pub(super) fn emit_sys_op(
    builder: &mut FunctionBuilder<'_>,
    op: SysOp,
    vals: &[Value],
    runtime: Option<FuncRef>,
) -> Result<Value, String> {
    let call = |builder: &mut FunctionBuilder<'_>, args: &[Value]| {
        let function = runtime.ok_or_else(|| format!("{op:?} has no runtime function"))?;
        let call = builder.ins().call(function, args);
        Ok::<Value, String>(builder.inst_results(call)[0])
    };
    Ok(match op {
        SysOp::Core(_) => call(builder, vals)?,
        SysOp::CoreUnit(_) => {
            let function = runtime.ok_or_else(|| format!("{op:?} has no runtime function"))?;
            builder.ins().call(function, vals);
            builder.ins().iconst(types::I64, 0)
        }
        SysOp::Sleep => {
            call(builder, vals)?;
            builder.ins().iconst(types::I64, 0)
        }
        SysOp::Scale(unit) => builder.ins().imul_imm(vals[0], unit),
        SysOp::SecsF64 => {
            let scale = builder.ins().f64const(NANOS_PER_SEC as f64);
            let ns = builder.ins().fmul(vals[0], scale);
            builder.ins().fcvt_to_sint_sat(types::I64, ns)
        }
        SysOp::Div(1) => vals[0],
        SysOp::Div(unit) => builder.ins().sdiv_imm(vals[0], unit),
        SysOp::AsSecsF64 => {
            let f = builder.ins().fcvt_from_sint(types::F64, vals[0]);
            let scale = builder.ins().f64const(NANOS_PER_SEC as f64);
            builder.ins().fdiv(f, scale)
        }
        SysOp::Mul => builder.ins().imul(vals[0], vals[1]),
        SysOp::DivBy => builder.ins().sdiv(vals[0], vals[1]),
        SysOp::Abs => {
            let neg = builder.ins().ineg(vals[0]);
            let is_neg = builder.ins().icmp_imm(IntCC::SignedLessThan, vals[0], 0);
            builder.ins().select(is_neg, neg, vals[0])
        }
        SysOp::Elapsed => {
            let now = call(builder, &[])?;
            builder.ins().isub(now, vals[0])
        }
        SysOp::Since => builder.ins().isub(vals[0], vals[1]),
        SysOp::Plus => builder.ins().iadd(vals[0], vals[1]),
    })
}

impl FnTranslator<'_, '_, '_> {
    /// Translates call arguments, or `None` if one diverged.
    fn translate_args(&mut self, args: &[MirCallArg]) -> Result<Option<Vec<Value>>, String> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            let v = self.translate_expr(&a.expr)?;
            if self.terminated {
                return Ok(None);
            }
            vals.push(v);
        }
        Ok(Some(vals))
    }

    /// `std.fs.*`, `std.path.*` and `std.time.*` calls.
    pub(super) fn try_translate_std_sys_call(
        &mut self,
        module: &str,
        name: &str,
        args: &[MirCallArg],
    ) -> Result<Option<Value>, String> {
        let prefix = match module {
            "std.fs" => "avocet_fs_",
            "std.path" => "avocet_path_",
            "std.env" => "avocet_env_",
            "std.io" => "avocet_io_",
            "std.process" => "avocet_process_",
            "std.time" => "",
            _ => return Ok(None),
        };
        let Some(vals) = self.translate_args(args)? else {
            return Ok(Some(Value::from_u32(0)));
        };
        if !prefix.is_empty() {
            return self.call_core(&format!("{prefix}{name}"), &vals).map(Some);
        }
        let per_unit = match name {
            "now" => return self.call_core("avocet_time_now_ns", &[]).map(Some),
            "unix_ms" => return self.call_core("avocet_time_unix_ms", &[]).map(Some),
            "sleep" => {
                self.call_core("avocet_time_sleep_ns", &vals)?;
                return Ok(Some(self.builder.ins().iconst(types::I64, 0)));
            }
            "secs_f64" => {
                let scale = self.builder.ins().f64const(NANOS_PER_SEC as f64);
                let ns = self.builder.ins().fmul(vals[0], scale);
                // Saturating: NaN becomes 0, out-of-range values clamp to `i64::MIN`/`MAX`.
                return Ok(Some(self.builder.ins().fcvt_to_sint_sat(types::I64, ns)));
            }
            "sec" => NANOS_PER_SEC,
            "ms" => 1_000_000,
            "us" => 1_000,
            "ns" => 1,
            other => return Err(format!("unknown 'std.time' function '{other}'")),
        };
        Ok(Some(self.builder.ins().imul_imm(vals[0], per_unit)))
    }

    /// Methods on `Duration` / `Instant` receivers.
    pub(super) fn try_translate_time_method(
        &mut self,
        receiver: &MirExpr,
        method: &str,
        args: &[MirCallArg],
    ) -> Result<Option<Value>, String> {
        let Some(recv_ty) = named(&receiver.ty).filter(|n| *n == DURATION || *n == INSTANT) else {
            return Ok(None);
        };
        let is_duration = recv_ty == DURATION;
        let Some(vals) = self.translate_operands(receiver, args)? else {
            return Ok(Some(Value::from_u32(0)));
        };
        let v = vals[0];
        let out = match (is_duration, method) {
            (true, "as_nanos") => v,
            (true, "as_micros") => self.builder.ins().sdiv_imm(v, 1_000),
            (true, "as_millis") => self.builder.ins().sdiv_imm(v, 1_000_000),
            (true, "as_secs") => self.builder.ins().sdiv_imm(v, NANOS_PER_SEC),
            (true, "as_secs_f64") => {
                let f = self.builder.ins().fcvt_from_sint(types::F64, v);
                let scale = self.builder.ins().f64const(NANOS_PER_SEC as f64);
                self.builder.ins().fdiv(f, scale)
            }
            (true, "mul") => self.builder.ins().imul(v, vals[1]),
            (true, "div") => self.emit_checked_idiv(v, vals[1], false, args[0].span),
            (true, "abs") => {
                let neg = self.builder.ins().ineg(v);
                let is_neg = self.builder.ins().icmp_imm(IntCC::SignedLessThan, v, 0);
                self.builder.ins().select(is_neg, neg, v)
            }
            (true, "to_str") => self.call_core("avocet_duration_fmt", &[v])?,
            (false, "elapsed") => {
                let now = self.call_core("avocet_time_now_ns", &[])?;
                self.builder.ins().isub(now, v)
            }
            (false, "since") => self.builder.ins().isub(v, vals[1]),
            (false, "plus") => self.builder.ins().iadd(v, vals[1]),
            (_, other) => return Err(format!("unknown method '{recv_ty}.{other}'")),
        };
        Ok(Some(out))
    }
}
