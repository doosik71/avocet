//! `std.core` / `std.collections` / `std.arena` code generation (Week 49), shared by the JIT and
//! AOT backends.
//!
//! - Built-in `str`, number, and list methods that the type checker leaves as calls map to an
//!   entry of `avocet_rt::CORE_FNS` (`s.trim()` → `avocet_str_trim`). Expanded methods
//!   (`map`, `filter`, `sort_by`, ...) arrive here already rewritten into loops.
//! - `std.arena.Pool<T>` is a runtime object (`avocet_arena_*`); `Id<T>` is the packed 64-bit
//!   handle `(generation << 32) | index`. Generations start at 1, so a valid `Id` is never 0
//!   and `Id<T>?` uses 0 for `none` with no box (see `jit_ffi::is_niche_optional`).

use avocet_hir::Ty;
use avocet_mir::{MirCallArg, MirExpr};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{InstBuilder, StackSlotData, StackSlotKind, Value, types};

use super::FnTranslator;

pub(crate) const ARENA_POOL: &str = "std.arena.Pool";
pub(crate) const ARENA_ID: &str = "std.arena.Id";

fn named_is(ty: &Ty, name: &str) -> bool {
    matches!(ty, Ty::Named { name: n, .. } if n == name)
}

/// The `avocet_rt::CORE_FNS` symbol for `receiver.method(..)`, if it is a runtime method.
fn core_symbol(recv: &Ty, method: &str) -> Option<&'static str> {
    Some(match (recv, method) {
        (Ty::Str, "ends_with") => "avocet_str_ends_with",
        (Ty::Str, "__find") => "avocet_str_find",
        (Ty::Str, "trim") => "avocet_str_trim",
        (Ty::Str, "trim_start") => "avocet_str_trim_start",
        (Ty::Str, "trim_end") => "avocet_str_trim_end",
        (Ty::Str, "to_upper") => "avocet_str_to_upper",
        (Ty::Str, "to_lower") => "avocet_str_to_lower",
        (Ty::Str, "replace") => "avocet_str_replace",
        (Ty::Str, "repeat") => "avocet_str_repeat",
        (Ty::Str, "split") => "avocet_str_split",
        (Ty::Str, "lines") => "avocet_str_lines",
        (Ty::Str, "chars") => "avocet_str_chars",
        (Ty::Str, "slice") => "avocet_str_slice",
        (Ty::Str, "compare") => "avocet_str_cmp",
        (Ty::Str, "__is_int") => "avocet_str_is_int",
        (Ty::Str, "__to_int") => "avocet_str_to_int",
        (Ty::Str, "__is_float") => "avocet_str_is_float",
        (Ty::Str, "__to_float") => "avocet_str_to_float",
        (Ty::Str, "pad_left") => "avocet_str_pad_left",
        (Ty::Str, "pad_right") => "avocet_str_pad_right",
        (Ty::Str, "__fmt") => "avocet_fmt_str",
        (Ty::F64, "__to_fixed") => "avocet_f64_to_fixed",
        (Ty::F64, "__fmt") => "avocet_fmt_f64",
        (Ty::U64, "__fmt") => "avocet_fmt_u64",
        (t, "__fmt") if t.is_int() => "avocet_fmt_i64",
        (Ty::List(_), "__reversed") => "avocet_list_reversed",
        (Ty::List(_), "__slice") => "avocet_list_slice",
        (Ty::List(_), "__concat") => "avocet_list_concat",
        (Ty::List(_), "__sorted_i64") => "avocet_list_sorted_i64",
        (Ty::List(_), "__sorted_u64") => "avocet_list_sorted_u64",
        (Ty::List(_), "__sorted_f64") => "avocet_list_sorted_f64",
        (Ty::List(_), "__sorted_f32") => "avocet_list_sorted_f32",
        (Ty::List(_), "__sorted_str") => "avocet_list_sorted_str",
        (Ty::List(_), "__join") => "avocet_str_join",
        _ => return None,
    })
}

impl FnTranslator<'_, '_, '_> {
    pub(super) fn call_core(&mut self, symbol: &str, args: &[Value]) -> Result<Value, String> {
        let idx = avocet_rt::core_fn_index(symbol)
            .ok_or_else(|| format!("runtime symbol '{symbol}' is not in avocet_rt::CORE_FNS"))?;
        let call = self.builder.ins().call(self.core_rt[idx], args);
        Ok(self.builder.inst_results(call)[0])
    }

    /// Translates the receiver and arguments, or `None` if a sub-expression diverged.
    pub(super) fn translate_operands(
        &mut self,
        receiver: &MirExpr,
        args: &[MirCallArg],
    ) -> Result<Option<Vec<Value>>, String> {
        let mut vals = Vec::with_capacity(args.len() + 1);
        for e in std::iter::once(receiver).chain(args.iter().map(|a| &a.expr)) {
            let v = self.translate_expr(e)?;
            if self.terminated {
                return Ok(None);
            }
            vals.push(v);
        }
        Ok(Some(vals))
    }

    /// `str` / number / list runtime methods and `std.arena.Pool` methods.
    pub(super) fn try_translate_core_method(
        &mut self,
        receiver: &MirExpr,
        method: &str,
        args: &[MirCallArg],
    ) -> Result<Option<Value>, String> {
        if named_is(&receiver.ty, ARENA_POOL) {
            return self.translate_pool_method(receiver, method, args).map(Some);
        }
        let Some(symbol) = core_symbol(&receiver.ty, method) else {
            return Ok(None);
        };
        let Some(vals) = self.translate_operands(receiver, args)? else {
            return Ok(Some(Value::from_u32(0)));
        };
        self.call_core(symbol, &vals).map(Some)
    }

    /// `std.arena.Pool.new<T>()` / `Pool.with_capacity<T>(n)`.
    pub(super) fn try_translate_arena_call(
        &mut self,
        module: &str,
        name: &str,
        args: &[MirCallArg],
    ) -> Result<Option<Value>, String> {
        if module != "std.arena" {
            return Ok(None);
        }
        let cap = match name {
            "Pool.new" => self.builder.ins().iconst(types::I64, 0),
            "Pool.with_capacity" => {
                let v = self.translate_expr(&args[0].expr)?;
                if self.terminated {
                    return Ok(Some(Value::from_u32(0)));
                }
                let zero = self.builder.ins().iconst(types::I64, 0);
                // A negative capacity request is treated as "no pre-allocation".
                let neg = self.builder.ins().icmp(IntCC::SignedLessThan, v, zero);
                self.builder.ins().select(neg, zero, v)
            }
            other => return Err(format!("unknown 'std.arena' function '{other}'")),
        };
        self.call_core("avocet_arena_new", &[cap]).map(Some)
    }

    /// A 8-byte stack slot for runtime out-parameters.
    fn out_slot(&mut self) -> (cranelift_codegen::ir::StackSlot, Value) {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            8,
            3,
        ));
        let addr = self.builder.ins().stack_addr(self.ptr_ty, slot, 0);
        (slot, addr)
    }

    fn translate_pool_method(
        &mut self,
        receiver: &MirExpr,
        method: &str,
        args: &[MirCallArg],
    ) -> Result<Value, String> {
        let elem_ty = match &receiver.ty {
            Ty::Named { args, .. } => args.first().cloned().unwrap_or(Ty::I64),
            _ => Ty::I64,
        };
        // `insert`, `set`, `remove` and `clear` update the pool in place: MVS copy-on-write
        // first. A stored value takes a reference (`translate_stored`).
        let updates = matches!(method, "insert" | "set" | "remove" | "clear");
        let mut vals = Vec::with_capacity(args.len() + 1);
        vals.push(if updates {
            self.unique_path(receiver)?
        } else {
            self.translate_expr(receiver)?
        });
        for (i, arg) in args.iter().enumerate() {
            if self.terminated {
                return Ok(Value::from_u32(0));
            }
            let stored = matches!((method, i), ("insert", 0) | ("set", 1));
            vals.push(if stored {
                self.translate_stored(&arg.expr)?
            } else {
                self.translate_expr(&arg.expr)?
            });
        }
        if self.terminated {
            return Ok(Value::from_u32(0));
        }
        let pool = vals[0];
        match method {
            "insert" => {
                let boxed = self.box_to_i64(vals[1], &elem_ty);
                self.call_core("avocet_arena_insert", &[pool, boxed])
            }
            "set" => {
                let boxed = self.box_to_i64(vals[2], &elem_ty);
                self.call_core("avocet_arena_set", &[pool, vals[1], boxed])
            }
            "contains" => self.call_core("avocet_arena_contains", &[pool, vals[1]]),
            "len" => self.call_core("avocet_arena_len", &[pool]),
            "is_empty" => {
                let len = self.call_core("avocet_arena_len", &[pool])?;
                let eq = self.builder.ins().icmp_imm(IntCC::Equal, len, 0);
                Ok(self.builder.ins().uextend(types::I64, eq))
            }
            "clear" => {
                let idx = avocet_rt::core_fn_index("avocet_arena_clear")
                    .ok_or("avocet_arena_clear is not in avocet_rt::CORE_FNS")?;
                self.builder.ins().call(self.core_rt[idx], &[pool]);
                Ok(self.builder.ins().iconst(types::I64, 0))
            }
            "get" | "remove" => {
                let (slot, addr) = self.out_slot();
                let f = if method == "get" {
                    "avocet_arena_get"
                } else {
                    "avocet_arena_remove"
                };
                let live = self.call_core(f, &[pool, vals[1], addr])?;
                let raw = self.builder.ins().stack_load(types::I64, slot, 0);
                let value = self.unbox_from_i64(raw, &elem_ty);
                let boxed = self.box_to_i64(value, &elem_ty);
                Ok(self.wrap_optional(live, boxed, &elem_ty))
            }
            other => Err(format!("unknown method 'std.arena.Pool.{other}'")),
        }
    }

    /// `live ? Some(raw) : none` for a boxed 8-byte payload of type `inner`.
    fn wrap_optional(&mut self, live: Value, raw: Value, inner: &Ty) -> Value {
        let opt_ty = Ty::Optional(Box::new(inner.clone()));
        if super::jit_ffi::is_niche_optional(&opt_ty) {
            // The payload itself is non-zero when present.
            let zero = self.builder.ins().iconst(types::I64, 0);
            return self.builder.ins().select(live, raw, zero);
        }
        let some_bb = self.builder.create_block();
        let merge_bb = self.builder.create_block();
        self.builder.append_block_param(merge_bb, types::I64);
        let zero = self.builder.ins().iconst(types::I64, 0);
        self.builder
            .ins()
            .brif(live, some_bb, &[], merge_bb, &[zero]);
        self.builder.switch_to_block(some_bb);
        self.builder.seal_block(some_bb);
        let tag = self.builder.ins().iconst(types::I64, 1);
        let c = self.builder.ins().call(self.rt.tagged_new1, &[tag, raw]);
        let boxed = self.builder.inst_results(c)[0];
        self.builder.ins().jump(merge_bb, &[boxed]);
        self.builder.switch_to_block(merge_bb);
        self.builder.seal_block(merge_bb);
        self.builder.block_params(merge_bb)[0]
    }

    /// `id.index` / `id.generation` on a packed `std.arena.Id<T>`.
    pub(super) fn translate_arena_id_field(&mut self, id: Value, field: &str) -> Option<Value> {
        match field {
            "index" => {
                let mask = self.builder.ins().iconst(types::I64, 0xFFFF_FFFF);
                Some(self.builder.ins().band(id, mask))
            }
            "generation" => Some(self.builder.ins().ushr_imm(id, 32)),
            _ => None,
        }
    }
}
