//! Must-analysis of successful bounds checks in the CFG, including while backedges.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::{MlirAttr, MlirFunc, MlirOp, MlirTerminator};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Value<'a> {
    Slot(&'a str),
    Param(&'a str),
    Constant(i64),
}

type Checked<'a> = HashSet<(Value<'a>, Value<'a>)>;

/// Returns the positions of checks whose base and index were already checked on every path.
pub(crate) fn redundant_checks(func: &MlirFunc) -> HashSet<(usize, usize)> {
    let slots: HashSet<_> = func
        .blocks
        .iter()
        .flat_map(|block| &block.ops)
        .filter_map(|op| match op {
            MlirOp::AvocetGeneric {
                op_name,
                result: Some((slot, _)),
                ..
            } if op_name == "avocet.alloca" => Some(slot.0.as_str()),
            _ => None,
        })
        .collect();
    let mut predecessors = vec![Vec::new(); func.blocks.len()];
    let mut successors = vec![Vec::new(); func.blocks.len()];
    let labels: HashMap<_, _> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| (block.label.as_str(), index))
        .collect();
    for (index, block) in func.blocks.iter().enumerate() {
        let targets = match &block.terminator {
            MlirTerminator::Br { target } => [Some(target), None],
            MlirTerminator::CondBr {
                then_target,
                else_target,
                ..
            } => [Some(then_target), Some(else_target)],
            MlirTerminator::Return { .. } => [None, None],
        };
        for target in targets.into_iter().flatten() {
            if let Some(&next) = labels.get(target.as_str()) {
                successors[index].push(next);
                predecessors[next].push(index);
            }
        }
    }
    let mut inputs = vec![None; func.blocks.len()];
    let mut outputs: Vec<Option<Checked<'_>>> = vec![None; func.blocks.len()];
    let mut queue = VecDeque::from([0]);
    while let Some(index) = queue.pop_front() {
        let input = if index == 0 {
            Checked::new()
        } else {
            let mut edges = predecessors[index]
                .iter()
                .filter_map(|&pred| outputs[pred].as_ref());
            let Some(first) = edges.next().cloned() else {
                continue;
            };
            edges.fold(first, |mut common, other| {
                common.retain(|fact| other.contains(fact));
                common
            })
        };
        if inputs[index].as_ref() == Some(&input) {
            continue;
        }
        inputs[index] = Some(input.clone());
        let output = transfer(func, &slots, index, input, |_, _| {});
        if outputs[index].as_ref() != Some(&output) {
            outputs[index] = Some(output);
            queue.extend(successors[index].iter().copied());
        }
    }
    let mut redundant = HashSet::new();
    for (index, facts) in inputs.into_iter().enumerate() {
        if let Some(facts) = facts {
            transfer(func, &slots, index, facts, |op, already_checked| {
                if already_checked {
                    redundant.insert((index, op));
                }
            });
        }
    }
    redundant
}

fn transfer<'a>(
    func: &'a MlirFunc,
    slots: &HashSet<&'a str>,
    block: usize,
    mut checked: Checked<'a>,
    mut check: impl FnMut(usize, bool),
) -> Checked<'a> {
    // A load denotes the current slot value only within this block and until the next write.
    let mut values: HashMap<&str, Value<'_>> = func
        .params
        .iter()
        .map(|param| (param.value.0.as_str(), Value::Param(param.value.0.as_str())))
        .collect();
    for (index, op) in func.blocks[block].ops.iter().enumerate() {
        match op {
            MlirOp::ConstInt { result, value, .. } | MlirOp::ConstIndex { result, value } => {
                values.insert(&result.0, Value::Constant(*value));
            }
            MlirOp::AvocetBoundsCheck {
                base,
                index: offset,
                ..
            } => {
                if let (Some(&base), Some(&offset)) =
                    (values.get(base.0.as_str()), values.get(offset.0.as_str()))
                {
                    check(index, !checked.insert((base, offset)));
                }
            }
            MlirOp::AvocetGeneric {
                op_name,
                result,
                operands,
                attrs,
            } => {
                match (op_name.as_str(), result, operands.as_slice()) {
                    ("avocet.load", Some((result, _)), [(slot, _)])
                        if slots.contains(slot.0.as_str()) =>
                    {
                        values.insert(&result.0, Value::Slot(&slot.0));
                    }
                    ("avocet.store", None, [(source, _), (slot, _)])
                        if slots.contains(slot.0.as_str()) =>
                    {
                        let destination = Value::Slot(&slot.0);
                        let source = values.get(source.0.as_str()).copied();
                        if source != Some(destination) {
                            overwrite_slot(&mut checked, &mut values, destination, source);
                        }
                    }
                    ("avocet.make_unique", Some((result, _)), [(source, _)])
                        if attrs.iter().any(|(key, value)| {
                            key == "kind" && matches!(value, MlirAttr::Str(kind) if kind == "list")
                        }) =>
                    {
                        if let Some(&value) = values.get(source.0.as_str()) {
                            // A copy of a list has the same length as the original.
                            values.insert(&result.0, value);
                        }
                    }
                    (
                        "avocet.alloca"
                        | "avocet.len"
                        | "avocet.index_get"
                        | "avocet.index_set"
                        | "avocet.defer_cleanup",
                        _,
                        _,
                    ) => {}
                    _ => forget_mutable_values(&mut checked, &mut values),
                }
            }
            MlirOp::FuncCall { .. }
            | MlirOp::AvocetTaskScope { .. }
            | MlirOp::AvocetTaskSpawn { .. }
            | MlirOp::ScfIf { .. }
            | MlirOp::ScfFor { .. }
            | MlirOp::AvocetDropReuse { .. }
            | MlirOp::MemRefStore { .. }
            | MlirOp::MemRefDealloc { .. } => {
                forget_mutable_values(&mut checked, &mut values);
            }
            _ => {}
        }
    }
    checked
}

fn forget_mutable_values<'a>(checked: &mut Checked<'a>, values: &mut HashMap<&'a str, Value<'a>>) {
    checked.clear();
    values.retain(|_, value| !matches!(value, Value::Slot(_)));
}

fn overwrite_slot<'a>(
    checked: &mut Checked<'a>,
    values: &mut HashMap<&'a str, Value<'a>>,
    destination: Value<'a>,
    source: Option<Value<'a>>,
) {
    checked.retain(|&(base, index)| base != destination && index != destination);
    values.retain(|_, value| *value != destination);
    if let Some(source) = source {
        let copies: Vec<_> = checked
            .iter()
            .filter(|&&(base, index)| base == source || index == source)
            .map(|&(base, index)| {
                (
                    if base == source { destination } else { base },
                    if index == source { destination } else { index },
                )
            })
            .collect();
        checked.extend(copies);
    }
}
