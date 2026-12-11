//! Canonical ABI adapters for Avocet exports. The guest runtime uses boxed strings,
//! eight-byte list slots, and eight-byte record fields. WIT's linear-memory layout
//! is independent of that representation.

use crate::dialect::MlirFunc;

use wit_parser::{
    Function, Int, Resolve, SizeAlign, Type, TypeDefKind, WorldItem,
    abi::{AbiVariant, WasmType},
};

use super::wasm_emit::{
    FN_ALLOC, FN_LIST_NEW, LIST_BUFFER, WasmFuncSig, WasmValType, finalize_wasm_body, wasm_i32,
    wasm_indexed, write_u32_leb,
};

type ExportBody = (String, WasmFuncSig, Vec<u8>);

pub(super) fn export_wrappers<'a>(
    resolve: &Resolve,
    world: wit_parser::WorldId,
    imports: u32,
    lookup: impl Fn(&str) -> Option<(u32, &'a MlirFunc)>,
) -> Result<Vec<ExportBody>, String> {
    let mut size = SizeAlign::default();
    size.fill(resolve);
    let mut result = Vec::new();
    for (key, item) in &resolve.worlds[world].exports {
        let WorldItem::Interface { id, .. } = item else {
            continue;
        };
        let interface = resolve.name_world_key(key);
        for f in resolve.interfaces[*id].functions.values() {
            let core = lookup(&f.name)
                .ok_or_else(|| format!("WIT export '{}' has no matching core function", f.name))?;
            let (sig, code) = encode(resolve, &size, f, core.0, core.1, imports)?;
            result.push((
                f.legacy_core_export_name(Some(&interface)).into_owned(),
                sig,
                code,
            ));
        }
    }
    Ok(result)
}

fn core_type(ty: WasmType) -> WasmValType {
    match ty {
        WasmType::I32 | WasmType::Pointer | WasmType::Length => WasmValType::I32,
        WasmType::I64 | WasmType::PointerOrI64 => WasmValType::I64,
        WasmType::F32 => WasmValType::F32,
        WasmType::F64 => WasmValType::F64,
    }
}

fn encode(
    resolve: &Resolve,
    size: &SizeAlign,
    function: &Function,
    target: u32,
    native: &MlirFunc,
    imports: u32,
) -> Result<(WasmFuncSig, Vec<u8>), String> {
    let sig = resolve.wasm_signature(AbiVariant::GuestExport, function);
    let params = sig.params.into_iter().map(core_type).collect::<Vec<_>>();
    let results = sig.results.into_iter().map(core_type).collect::<Vec<_>>();
    let mut w = Wrapper {
        size,
        resolve,
        params: params.len() as u32,
        locals: Vec::new(),
        code: Vec::new(),
        imports,
    };
    if function.params.len() != native.params.len() {
        return Err(format!(
            "core argument count does not match WIT export '{}'",
            function.name
        ));
    }
    let mut mutable = Vec::new();
    let types = function.params.iter().map(|(_, ty)| ty);
    let mut input = 0;
    for (i, (offset, ty)) in size.field_offsets(types).into_iter().enumerate() {
        if sig.indirect_params {
            w.lift_memory(ty, 0, offset.size_wasm32() as u32)?;
        } else {
            w.lift_flat(ty, &mut input)?;
        }
        if native.params[i].attrs.iter().any(|(key, value)| {
            key == "avocet.ownership"
                && matches!(value, crate::MlirAttr::Str(ownership) if ownership == "mut")
        }) {
            let arg = w.save(w.value_type(ty)?);
            let slot = w.alloc_fixed(8);
            w.get(slot);
            w.get(arg);
            w.avocet_store(ty, 0)?;
            w.get(slot);
            mutable.push((*ty, slot));
        }
    }
    w.call(target);
    if let Some(ty) = &function.result {
        let count = mutable.len() + usize::from(native.return_ty.is_some());
        let value = if count == 1 {
            if let Some((mutable_ty, slot)) = mutable.first() {
                w.get(*slot);
                w.avocet_load(mutable_ty, 0)?;
            }
            w.save(w.value_type(ty)?)
        } else {
            let Shape::Record(results) = w.shape(ty)? else {
                return Err(format!(
                    "mutable parameters need a tuple result in '{}'",
                    function.name
                ));
            };
            let original = if native.return_ty.is_some() {
                Some(w.save(w.value_type(&results[0])?))
            } else {
                None
            };
            let tuple = w.alloc_fixed((count * 8) as u32);
            if let Some(original) = original {
                w.get(tuple);
                w.get(original);
                w.avocet_store(&results[0], 0)?;
            }
            let offset = usize::from(original.is_some());
            for (i, (mutable_ty, slot)) in mutable.iter().enumerate() {
                w.get(tuple);
                w.get(*slot);
                w.avocet_load(mutable_ty, 0)?;
                w.avocet_store(mutable_ty, ((i + offset) * 8) as u32)?;
            }
            tuple
        };
        if sig.retptr {
            let ptr = w.alloc_fixed(size.size(ty).size_wasm32() as u32);
            w.lower_memory(ty, value, ptr, 0)?;
            w.get(ptr);
        } else {
            w.lower_flat(ty, value)?;
        }
    }
    let code = finalize_wasm_body(&w.locals, &w.code);
    Ok((WasmFuncSig { params, results }, code))
}

struct Wrapper<'a> {
    resolve: &'a Resolve,
    size: &'a SizeAlign,
    params: u32,
    locals: Vec<WasmValType>,
    code: Vec<u8>,
    imports: u32,
}

enum Shape {
    Scalar(WasmValType, u8, u8),
    String,
    List(Type),
    Record(Vec<Type>),
    Variant(Variant),
}

struct Variant {
    cases: Vec<Option<Type>>,
    tag: Int,
    optional: bool,
    inline_fields: bool,
}

impl Variant {
    fn tag_load(&self) -> u8 {
        match self.tag {
            Int::U8 => 0x2D,
            Int::U16 => 0x2F,
            Int::U32 => 0x28,
            Int::U64 => unreachable!("variant tags are at most 32 bits"),
        }
    }

    fn tag_store(&self) -> u8 {
        match self.tag {
            Int::U8 => 0x3A,
            Int::U16 => 0x3B,
            Int::U32 => 0x36,
            Int::U64 => unreachable!("variant tags are at most 32 bits"),
        }
    }
}

impl Wrapper<'_> {
    fn shape(&self, ty: &Type) -> Result<Shape, String> {
        use {Shape::*, WasmValType::*};
        Ok(match ty {
            Type::Bool | Type::U8 => Scalar(I32, 0x2D, 0x3A),
            Type::S8 => Scalar(I32, 0x2C, 0x3A),
            Type::U16 => Scalar(I32, 0x2F, 0x3B),
            Type::S16 => Scalar(I32, 0x2E, 0x3B),
            Type::U32 | Type::S32 | Type::Char => Scalar(I32, 0x28, 0x36),
            Type::U64 | Type::S64 => Scalar(I64, 0x29, 0x37),
            Type::F32 => Scalar(F32, 0x2A, 0x38),
            Type::F64 => Scalar(F64, 0x2B, 0x39),
            Type::String => String,
            Type::Id(id) => match &self.resolve.types[*id].kind {
                TypeDefKind::Type(alias) => return self.shape(alias),
                TypeDefKind::List(elem) => List(*elem),
                TypeDefKind::Record(record) => Record(record.fields.iter().map(|f| f.ty).collect()),
                TypeDefKind::Tuple(tuple) => Record(tuple.types.clone()),
                TypeDefKind::Option(ty) => Variant(self::Variant {
                    cases: vec![None, Some(*ty)],
                    tag: Int::U8,
                    optional: true,
                    inline_fields: false,
                }),
                TypeDefKind::Result(result) => Variant(self::Variant {
                    cases: vec![result.ok, result.err],
                    tag: Int::U8,
                    optional: false,
                    inline_fields: false,
                }),
                TypeDefKind::Enum(en) => Variant(self::Variant {
                    cases: vec![None; en.cases.len()],
                    tag: en.tag(),
                    optional: false,
                    inline_fields: false,
                }),
                TypeDefKind::Variant(variant) => Variant(self::Variant {
                    cases: variant.cases.iter().map(|case| case.ty).collect(),
                    tag: variant.tag(),
                    optional: false,
                    inline_fields: true,
                }),
                other => return Err(format!("unsupported Avocet canonical ABI type: {other:?}")),
            },
            Type::ErrorContext => return Err("unsupported canonical ABI error context".into()),
        })
    }

    fn value_type(&self, ty: &Type) -> Result<WasmValType, String> {
        Ok(match self.shape(ty)? {
            Shape::Scalar(ty, ..) => ty,
            _ => WasmValType::I32,
        })
    }

    fn get(&mut self, local: u32) {
        wasm_indexed(&mut self.code, 0x20, local);
    }

    fn set(&mut self, local: u32) {
        wasm_indexed(&mut self.code, 0x21, local);
    }

    fn save(&mut self, ty: WasmValType) -> u32 {
        let index = self.params + self.locals.len() as u32;
        self.locals.push(ty);
        self.set(index);
        index
    }

    fn i32(&mut self, value: u32) {
        wasm_i32(&mut self.code, value as i32);
    }

    fn op(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn mem(&mut self, op: u8, offset: u32) {
        self.op(&[op, 0]);
        write_u32_leb(&mut self.code, offset);
    }

    fn call(&mut self, index: u32) {
        wasm_indexed(&mut self.code, 0x10, index);
    }

    fn alloc(&mut self) {
        self.call(self.imports + FN_ALLOC);
    }

    fn alloc_fixed(&mut self, size: u32) -> u32 {
        self.i32(size);
        self.alloc();
        self.save(WasmValType::I32)
    }

    fn avocet_load(&mut self, ty: &Type, offset: u32) -> Result<(), String> {
        self.mem(
            match self.value_type(ty)? {
                WasmValType::I32 => 0x28,
                WasmValType::I64 => 0x29,
                WasmValType::F32 => 0x2A,
                WasmValType::F64 => 0x2B,
            },
            offset,
        );
        Ok(())
    }

    fn avocet_store(&mut self, ty: &Type, offset: u32) -> Result<(), String> {
        self.mem(
            match self.value_type(ty)? {
                WasmValType::I32 => 0x36,
                WasmValType::I64 => 0x37,
                WasmValType::F32 => 0x38,
                WasmValType::F64 => 0x39,
            },
            offset,
        );
        Ok(())
    }

    fn lift_flat(&mut self, ty: &Type, input: &mut u32) -> Result<(), String> {
        match self.shape(ty)? {
            Shape::Scalar(..) => {
                self.get(*input);
                *input += 1;
            }
            Shape::String => {
                self.lift_string(*input, *input + 1);
                *input += 2;
            }
            Shape::List(inner) => {
                self.lift_list(&inner, *input, *input + 1)?;
                *input += 2;
            }
            Shape::Record(fields) => {
                let record = self.alloc_fixed((fields.len() * 8) as u32);
                for (i, field) in fields.iter().enumerate() {
                    self.get(record);
                    self.lift_flat(field, input)?;
                    self.avocet_store(field, (i * 8) as u32)?;
                }
                self.get(record);
            }
            Shape::Variant(variant) => {
                let tag = *input;
                let mut flat = Vec::new();
                self.resolve.push_flat(ty, &mut flat);
                *input += flat.len() as u32;
                self.lift_variant(&variant, tag, |w, case| {
                    let mut case_flat = Vec::new();
                    w.resolve.push_flat(case, &mut case_flat);
                    let mut start = w.params + w.locals.len() as u32;
                    for (i, (from, to)) in flat[1..].iter().zip(case_flat).enumerate() {
                        w.get(tag + 1 + i as u32);
                        w.reinterpret(core_type(*from), core_type(to));
                        w.save(core_type(to));
                    }
                    w.lift_flat(case, &mut start)
                })?;
            }
        }
        Ok(())
    }

    fn lift_memory(&mut self, ty: &Type, ptr: u32, offset: u32) -> Result<(), String> {
        match self.shape(ty)? {
            Shape::Scalar(_, load, _) => {
                self.get(ptr);
                self.mem(load, offset);
            }
            Shape::String | Shape::List(_) => {
                self.get(ptr);
                self.mem(0x28, offset);
                let data = self.save(WasmValType::I32);
                self.get(ptr);
                self.mem(0x28, offset + 4);
                let len = self.save(WasmValType::I32);
                if let Shape::List(inner) = self.shape(ty)? {
                    self.lift_list(&inner, data, len)?;
                } else {
                    self.lift_string(data, len);
                }
            }
            Shape::Record(fields) => {
                let record = self.alloc_fixed((fields.len() * 8) as u32);
                for (i, (field_offset, field)) in
                    self.size.field_offsets(&fields).into_iter().enumerate()
                {
                    self.get(record);
                    self.lift_memory(field, ptr, offset + field_offset.size_wasm32() as u32)?;
                    self.avocet_store(field, (i * 8) as u32)?;
                }
                self.get(record);
            }
            Shape::Variant(variant) => {
                self.get(ptr);
                self.mem(variant.tag_load(), offset);
                let tag = self.save(WasmValType::I32);
                let payload = self
                    .size
                    .payload_offset(variant.tag, variant.cases.iter().map(Option::as_ref))
                    .size_wasm32() as u32;
                self.lift_variant(&variant, tag, |w, case| {
                    w.lift_memory(case, ptr, offset + payload)
                })?;
            }
        }
        Ok(())
    }

    fn reinterpret(&mut self, from: WasmValType, to: WasmValType) {
        use WasmValType::*;
        if from == to {
            return;
        }
        let bits = match from {
            F32 => {
                self.op(&[0xBC]);
                I32
            }
            F64 => {
                self.op(&[0xBD]);
                I64
            }
            other => other,
        };
        let target = match to {
            F32 | I32 => I32,
            F64 | I64 => I64,
        };
        match (bits, target) {
            (I64, I32) => self.op(&[0xA7]),
            (I32, I64) => self.op(&[0xAD]),
            _ => {}
        }
        match to {
            F32 => self.op(&[0xBE]),
            F64 => self.op(&[0xBF]),
            _ => {}
        }
    }

    fn inline_variant_fields(
        &self,
        variant: &Variant,
        ty: &Type,
    ) -> Result<Option<Vec<Type>>, String> {
        Ok(match self.shape(ty)? {
            Shape::Record(fields) if variant.inline_fields => Some(fields),
            _ => None,
        })
    }

    fn lift_variant(
        &mut self,
        variant: &Variant,
        tag: u32,
        mut payload: impl FnMut(&mut Self, &Type) -> Result<(), String>,
    ) -> Result<(), String> {
        self.i32(0);
        let result = self.save(WasmValType::I32);
        for (index, ty) in variant.cases.iter().enumerate() {
            if variant.optional && index == 0 {
                continue;
            }
            self.get(tag);
            self.i32(index as u32);
            self.op(&[0x46, 0x04, 0x40]);
            let fields = ty
                .as_ref()
                .map(|ty| self.inline_variant_fields(variant, ty))
                .transpose()?
                .flatten();
            self.i32(
                8 + fields
                    .as_ref()
                    .map_or(u32::from(ty.is_some()) * 8, |p| p.len() as u32 * 8),
            );
            self.alloc();
            self.set(result);
            self.get(result);
            self.get(tag);
            self.op(&[0xAD]);
            self.mem(0x37, 0);
            if let Some(ty) = ty {
                payload(self, ty)?;
                let val = self.save(self.value_type(ty)?);
                if let Some(fields) = fields {
                    for (i, field) in fields.iter().enumerate() {
                        self.get(result);
                        self.get(val);
                        self.avocet_load(field, (i * 8) as u32)?;
                        self.avocet_store(field, ((i + 1) * 8) as u32)?;
                    }
                } else {
                    self.get(result);
                    self.get(val);
                    self.avocet_store(ty, 8)?;
                }
            }
            self.op(&[0x0B]);
        }
        self.get(result);
        Ok(())
    }

    fn variant_tag(&mut self, variant: &Variant, value: u32) {
        self.get(value);
        if variant.optional {
            self.op(&[0x45, 0x45]); // null is none, a box is some
        } else {
            self.mem(0x28, 0);
        }
    }

    fn lift_string(&mut self, ptr: u32, len: u32) {
        self.get(len);
        self.i32(i32::MAX as u32 - 16);
        self.op(&[0x4B, 0x04, 0x40, 0x00, 0x0B]);
        self.get(len);
        self.i32(8);
        self.op(&[0x6A]);
        self.alloc();
        let string = self.save(WasmValType::I32);
        self.get(string);
        self.get(len);
        self.op(&[0xAD]);
        self.mem(0x37, 0);
        self.get(string);
        self.i32(8);
        self.op(&[0x6A]);
        self.get(ptr);
        self.get(len);
        self.op(&[0xFC, 10, 0, 0]);
        self.get(string);
    }

    fn address(&mut self, base: u32, index: u32, stride: u32) {
        self.get(base);
        self.get(index);
        self.i32(stride);
        self.op(&[0x6C, 0x6A]);
    }

    fn list_loop(&mut self, len: u32) -> u32 {
        self.i32(0);
        let i = self.save(WasmValType::I32);
        self.op(&[0x02, 0x40, 0x03, 0x40]);
        self.get(i);
        self.get(len);
        self.op(&[0x4F, 0x0D, 1]);
        i
    }

    fn end_list_loop(&mut self, i: u32) {
        self.get(i);
        self.i32(1);
        self.op(&[0x6A]);
        self.set(i);
        self.op(&[0x0C, 0, 0x0B, 0x0B]);
    }

    fn lift_list(&mut self, elem: &Type, ptr: u32, len: u32) -> Result<(), String> {
        let stride = self.size.size(elem).size_wasm32() as u32;
        self.get(len);
        self.op(&[0xAD]);
        self.call(self.imports + FN_LIST_NEW);
        let list = self.save(WasmValType::I32);
        self.get(list);
        self.mem(0x28, LIST_BUFFER);
        let buf = self.save(WasmValType::I32);
        let i = self.list_loop(len);
        self.address(buf, i, 8);
        self.address(ptr, i, stride);
        let slot = self.save(WasmValType::I32);
        self.lift_memory(elem, slot, 0)?;
        self.avocet_store(elem, 0)?;
        self.end_list_loop(i);
        self.get(list);
        Ok(())
    }

    fn lower_flat(&mut self, ty: &Type, value: u32) -> Result<(), String> {
        match self.shape(ty)? {
            Shape::Scalar(..) => self.get(value),
            Shape::Record(fields) => {
                for (i, field) in fields.iter().enumerate() {
                    self.get(value);
                    self.avocet_load(field, (i * 8) as u32)?;
                    let value = self.save(self.value_type(field)?);
                    self.lower_flat(field, value)?;
                }
            }
            Shape::Variant(variant) if variant.cases.iter().all(Option::is_none) => {
                self.variant_tag(&variant, value);
            }
            _ => return Err("expected an indirect WIT result".into()),
        }
        Ok(())
    }

    fn lower_memory(&mut self, ty: &Type, value: u32, ptr: u32, offset: u32) -> Result<(), String> {
        match self.shape(ty)? {
            Shape::Scalar(_, _, store) => {
                self.get(ptr);
                self.get(value);
                self.mem(store, offset);
            }
            Shape::String => {
                self.get(ptr);
                self.get(value);
                self.i32(8);
                self.op(&[0x6A]);
                self.mem(0x36, offset);
                self.get(ptr);
                self.get(value);
                self.mem(0x28, 0);
                self.mem(0x36, offset + 4);
            }
            Shape::List(elem) => self.lower_list(&elem, value, ptr, offset)?,
            Shape::Record(fields) => {
                for (i, (field_offset, field)) in
                    self.size.field_offsets(&fields).into_iter().enumerate()
                {
                    self.get(value);
                    self.avocet_load(field, (i * 8) as u32)?;
                    let item = self.save(self.value_type(field)?);
                    self.lower_memory(
                        field,
                        item,
                        ptr,
                        offset + field_offset.size_wasm32() as u32,
                    )?;
                }
            }
            Shape::Variant(variant) => {
                self.get(ptr);
                self.variant_tag(&variant, value);
                let tag = self.save(WasmValType::I32);
                self.get(tag);
                self.mem(variant.tag_store(), offset);
                let payload = self
                    .size
                    .payload_offset(variant.tag, variant.cases.iter().map(Option::as_ref))
                    .size_wasm32() as u32;
                for (index, case) in variant.cases.iter().enumerate() {
                    let Some(case) = case else { continue };
                    self.get(tag);
                    self.i32(index as u32);
                    self.op(&[0x46, 0x04, 0x40]);
                    self.get(value);
                    if self.inline_variant_fields(&variant, case)?.is_some() {
                        self.i32(8);
                        self.op(&[0x6A]);
                    } else {
                        self.avocet_load(case, 8)?;
                    }
                    let field = self.save(self.value_type(case)?);
                    self.lower_memory(case, field, ptr, offset + payload)?;
                    self.op(&[0x0B]);
                }
            }
        }
        Ok(())
    }

    fn lower_list(&mut self, elem: &Type, list: u32, ret: u32, offset: u32) -> Result<(), String> {
        let stride = self.size.size(elem).size_wasm32() as u32;
        self.get(list);
        self.mem(0x28, 0);
        let len = self.save(WasmValType::I32);
        if let Some(max_len) = (i32::MAX as u32).checked_div(stride) {
            self.get(len);
            self.i32(max_len);
            self.op(&[0x4B, 0x04, 0x40, 0x00, 0x0B]);
        }
        self.get(len);
        self.i32(stride);
        self.op(&[0x6C]);
        self.alloc();
        let destination = self.save(WasmValType::I32);
        self.get(ret);
        self.get(destination);
        self.mem(0x36, offset);
        self.get(ret);
        self.get(len);
        self.mem(0x36, offset + 4);
        self.get(list);
        self.mem(0x28, LIST_BUFFER);
        let source = self.save(WasmValType::I32);

        let i = self.list_loop(len);
        self.address(source, i, 8);
        self.avocet_load(elem, 0)?;
        let item = self.save(self.value_type(elem)?);
        self.address(destination, i, stride);
        let slot = self.save(WasmValType::I32);
        self.lower_memory(elem, item, slot, 0)?;
        self.end_list_loop(i);
        Ok(())
    }
}
