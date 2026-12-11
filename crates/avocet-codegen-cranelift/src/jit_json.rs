//! Projects concrete MIR types onto the native JSON codec's layout descriptor.

use avocet_hir::{HirStruct, Ty};
use avocet_rt::json::JsonType;

pub(super) fn runtime_symbol(callee: &str) -> Option<&'static str> {
    match callee.split_once('$')?.0 {
        "std.json.encode" => Some("avocet_json_encode"),
        "std.json.decode" => Some("avocet_json_decode"),
        "std.http.get_json" => Some("avocet_http_get_json"),
        _ => None,
    }
}

pub(crate) fn descriptor(callee: &str, structs: &[HirStruct]) -> Result<Option<String>, String> {
    if runtime_symbol(callee).is_none() {
        return Ok(None);
    }
    let (_, encoded_ty) = callee.split_once('$').expect("typed JSON call");
    let ty = serde_json::from_str(encoded_ty).map_err(|error| error.to_string())?;
    Ok(Some(layout(structs, &ty, &mut Vec::new())?.descriptor()))
}

fn layout(structs: &[HirStruct], ty: &Ty, active: &mut Vec<String>) -> Result<JsonType, String> {
    let unsupported = || format!("type '{ty}' has no native JSON layout");
    Ok(match ty {
        Ty::Unit => JsonType::Unit,
        Ty::Bool => JsonType::Bool,
        Ty::I8 => JsonType::Signed(8),
        Ty::I16 => JsonType::Signed(16),
        Ty::I32 => JsonType::Signed(32),
        Ty::I64 => JsonType::Signed(64),
        Ty::U8 => JsonType::Unsigned(8),
        Ty::U16 => JsonType::Unsigned(16),
        Ty::U32 => JsonType::Unsigned(32),
        Ty::U64 => JsonType::Unsigned(64),
        Ty::F32 => JsonType::F32,
        Ty::F64 => JsonType::F64,
        Ty::Str => JsonType::String,
        Ty::List(elem) => JsonType::List(Box::new(layout(structs, elem, active)?)),
        Ty::Optional(elem) if !matches!(**elem, Ty::Optional(_) | Ty::Unit) => {
            JsonType::Optional(Box::new(layout(structs, elem, active)?))
        }
        Ty::Tuple(elems) if elems.is_empty() => JsonType::Unit,
        Ty::Tuple(elems) => JsonType::Tuple(
            elems
                .iter()
                .map(|elem| layout(structs, elem, active))
                .collect::<Result<_, _>>()?,
        ),
        Ty::Map { key, value }
            if **key == Ty::Str && super::jit_values::value_kind(value).is_some() =>
        {
            JsonType::Map(Box::new(layout(structs, value, active)?))
        }
        Ty::Named { name, args } if args.is_empty() && !active.contains(name) => {
            let def = structs
                .iter()
                .find(|def| def.name == *name)
                .ok_or_else(unsupported)?;
            active.push(name.clone());
            let fields = def
                .fields
                .iter()
                .map(|field| Ok((field.name.clone(), layout(structs, &field.ty, active)?)))
                .collect::<Result<_, String>>()?;
            active.pop();
            JsonType::Record(fields)
        }
        _ => return Err(unsupported()),
    })
}
