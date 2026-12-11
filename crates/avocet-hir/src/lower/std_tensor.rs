use avocet_diag::{ByteSpan, ErrorCode};
use avocet_parser as ast;

use super::{BodyChecker, Lowerer, py};
use crate::hir::{HirCallee, HirExpr, HirExprKind};
use crate::ty::{TENSOR, Ty};

fn element_kind(ty: &Ty) -> Option<i64> {
    Some(match ty {
        Ty::F32 => 0,
        Ty::F64 => 1,
        Ty::I32 => 2,
        Ty::I64 => 3,
        _ => return None,
    })
}

fn tensor(elem: Ty) -> Ty {
    Ty::Named {
        name: TENSOR.into(),
        args: vec![elem],
    }
}

fn list(elem: Ty) -> Ty {
    Ty::List(Box::new(elem))
}

fn result(ok: Ty, err: Ty) -> Ty {
    Ty::Result {
        ok: Box::new(ok),
        err: Box::new(err),
    }
}

fn error(span: ByteSpan) -> HirExpr {
    HirExpr {
        kind: HirExprKind::Error,
        ty: Ty::Error,
        span,
    }
}

fn call(name: &str, args: Vec<HirExpr>, ty: Ty, span: ByteSpan) -> HirExpr {
    HirExpr {
        kind: HirExprKind::Call {
            callee: HirCallee::ImportedFunction {
                module: "std.tensor".into(),
                name: name.into(),
                param_muts: vec![false; args.len()],
            },
            args,
        },
        ty,
        span,
    }
}

impl Lowerer<'_> {
    pub(super) fn resolve_tensor_type(&mut self, args: Vec<Ty>, span: ByteSpan) -> Ty {
        if let [elem] = args.as_slice()
            && element_kind(elem).is_some()
        {
            return tensor(elem.clone());
        }
        self.emit_error(
            ErrorCode::E4003,
            "Tensor<T> needs one supported numeric element type.",
            span,
            "choose f32, f64, i32, or i64",
        );
        Ty::Error
    }
}

impl BodyChecker<'_, '_> {
    pub(super) fn check_tensor_constructor(
        &mut self,
        name: &ast::Ident,
        type_args: &[Ty],
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let (params, err) = match name.name.as_str() {
            "from_list" => (2, Ty::Str),
            "from_dlpack" => (1, py::py_error_ty()),
            _ => {
                self.lowerer.emit_error(
                    ErrorCode::E4002,
                    format!("Unknown function 'std.tensor.{}'.", name.name),
                    name.span,
                    "available: from_list, from_dlpack",
                );
                return error(span);
            }
        };
        let [elem] = type_args else {
            self.lowerer.emit_error(
                ErrorCode::E4003,
                "Tensor constructors need one element type.",
                name.span,
                "write an explicit element type, e.g. from_list<f32>",
            );
            return error(span);
        };
        let Some(kind) = element_kind(elem) else {
            self.lowerer.emit_error(
                ErrorCode::E4001,
                format!("Unsupported tensor element type '{elem}'."),
                name.span,
                "choose f32, f64, i32, or i64",
            );
            return error(span);
        };
        let expected = if params == 2 {
            vec![list(elem.clone()), list(Ty::I64)]
        } else {
            vec![py::py_object_ty()]
        };
        let mut lowered = self.check_args(name, args, &expected);
        lowered.push(HirExpr {
            kind: HirExprKind::IntLit(kind.to_string()),
            ty: Ty::I64,
            span: name.span,
        });
        call(&name.name, lowered, result(tensor(elem.clone()), err), span)
    }

    pub(super) fn check_tensor_method(
        &mut self,
        recv: HirExpr,
        name: &ast::Ident,
        args: &[ast::Expr],
        span: ByteSpan,
    ) -> HirExpr {
        let Ty::Named { args: types, .. } = &recv.ty else {
            unreachable!()
        };
        let elem = &types[0];
        let receiver = recv.ty.clone();
        let same = result(receiver.clone(), Ty::Str);
        let (params, ret) = match name.name.as_str() {
            "shape" => (vec![], list(Ty::I64)),
            "device_type" | "device_id" => (vec![], Ty::I64),
            "to_list" => (vec![], result(list(elem.clone()), Ty::Str)),
            "to_cpu" => (vec![], same),
            "to_cuda" => (vec![Ty::I64], same),
            "to_dlpack" => (vec![], result(py::py_object_ty(), py::py_error_ty())),
            "add" | "matmul" => (vec![receiver], same),
            _ => {
                self.lowerer.emit_error(ErrorCode::E4008, format!("Unknown tensor method '{}'.", name.name), name.span, "available: shape, device_type, device_id, to_list, to_cpu, to_cuda, to_dlpack, add, matmul");
                return error(span);
            }
        };
        let mut lowered = vec![recv];
        lowered.extend(self.check_args(name, args, &params));
        call(&name.name, lowered, ret, span)
    }
}
