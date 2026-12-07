//! MVS-Driven Automatic `noalias` / `readonly` Parameter Attribute Pass (Week 29, RFC-0003 §4.1).
//!
//! Because Avocet's Mutable Value Semantics (MVS, RFC-0001 §1.2, enforced by `E2041`) guarantees
//! exclusive mutable access at every call site:
//!
//! - Every **`mut` parameter** (`avocet.ownership = "mut"`) can NEVER alias any other pointer
//!   parameter → unconditionally tagged `{llvm.noalias = true}` (emitting `ptr noalias` in LLVM IR).
//! - Every **`borrowed` pointer/array/struct parameter** (`avocet.ownership = "borrowed"`) is
//!   strictly read-only and cannot be mutated via any aliasing `mut` parameter during the call →
//!   tagged `{llvm.noalias = true, llvm.readonly = true}` (sound under LLVM LangRef `noalias`
//!   semantics because no aliasing write can occur during execution of the callee).
//! - Every **`owned` heap parameter** (`avocet.ownership = "owned"`, e.g. FBIP struct update)
//!   passed as a pointer is tagged `{llvm.noalias = true}` when uniquely owned or non-aliased with
//!   any mutable parameter.

use crate::dialect::{MlirAttr, MlirModule, MlirParam, MlirType};

/// Summary statistics of MVS-driven `noalias` / `readonly` parameter annotations.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct NoAliasStats {
    pub mut_noalias_params: usize,
    pub borrowed_readonly_noalias_params: usize,
    pub owned_noalias_params: usize,
    pub total_noalias_params: usize,
}

/// Returns `true` if a parameter of MLIR type `ty` (or `mut` ownership) is lowered as an LLVM
/// pointer (`ptr`) eligible for LLVM `noalias` / `readonly` attributes.
pub fn is_pointer_param(ty: &MlirType, ownership: &str) -> bool {
    if ownership == "mut" {
        return true;
    }
    matches!(
        ty,
        MlirType::MemRefDyn(_)
            | MlirType::MemRef0D(_)
            | MlirType::TensorDyn(_)
            | MlirType::AvocetObj
            | MlirType::AvocetStr
            | MlirType::AvocetList
            | MlirType::AvocetPtr
            | MlirType::AvocetReuseToken
            | MlirType::AvocetTaskHandle
    )
}

/// Applies MVS-guaranteed `llvm.noalias` and `llvm.readonly` parameter attributes across all
/// functions in `module`.
pub fn apply_mvs_noalias_attributes(module: &mut MlirModule) -> NoAliasStats {
    let mut stats = NoAliasStats::default();
    for func in &mut module.functions {
        for param in &mut func.params {
            let ownership = param_ownership(param);
            if !is_pointer_param(&param.ty, ownership) {
                continue;
            }
            match ownership {
                "mut" => {
                    set_bool_attr(&mut param.attrs, "llvm.noalias", true);
                    stats.mut_noalias_params += 1;
                    stats.total_noalias_params += 1;
                }
                "borrowed" => {
                    set_bool_attr(&mut param.attrs, "llvm.noalias", true);
                    set_bool_attr(&mut param.attrs, "llvm.readonly", true);
                    stats.borrowed_readonly_noalias_params += 1;
                    stats.total_noalias_params += 1;
                }
                "owned" => {
                    set_bool_attr(&mut param.attrs, "llvm.noalias", true);
                    stats.owned_noalias_params += 1;
                    stats.total_noalias_params += 1;
                }
                _ => {}
            }
        }
    }
    stats
}

pub(crate) fn param_ownership(param: &MlirParam) -> &str {
    param
        .attrs
        .iter()
        .find_map(|(k, v)| match v {
            MlirAttr::Str(s) if k == "avocet.ownership" => Some(s.as_str()),
            _ => None,
        })
        .unwrap_or("borrowed")
}

pub(crate) fn param_has_bool_attr(param: &MlirParam, key: &str) -> bool {
    param
        .attrs
        .iter()
        .any(|(k, v)| k == key && matches!(v, MlirAttr::Bool(true)))
}

fn set_bool_attr(attrs: &mut Vec<(String, MlirAttr)>, key: &str, val: bool) {
    if let Some((_, existing)) = attrs.iter_mut().find(|(k, _)| k == key) {
        *existing = MlirAttr::Bool(val);
    } else {
        attrs.push((key.to_string(), MlirAttr::Bool(val)));
    }
}
