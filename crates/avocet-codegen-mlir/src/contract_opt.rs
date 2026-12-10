//! `avocet.assume` Symbolic Range Propagation & Array Bounds-Check Elimination Pass
//! (Week 28, RFC-0003 §2–3).
//!
//! ## Algorithm
//!
//! 1. **SSA Provenance & Induction-Variable Analysis**:
//!    - Maps SSA values (`%argN`, `avocet.load(%slot)`, `avocet.len(%arr)`, `arith.constant`)
//!      back to symbolic integer terms (`SymTerm::Var`, `SymTerm::Len`, `SymTerm::Const`).
//!    - Identifies monotonic non-negative loop induction variables (`let mut i = 0; ...; i += 1`)
//!      whose initial value is `c0 >= 0` and every subsequent update adds a positive constant.
//! 2. **Dominator-Scoped Fact Propagation**:
//!    - Propagates facts from every `avocet.assume` (from `requires` preconditions) down the
//!      dominator tree:
//!      - Equality equivalence classes (`a.len == b.len`, `n == a.len`)
//!      - Strict/non-strict inequalities (`idx >= 0`, `idx < a.len`, `a.len > 0`, `n <= a.len`)
//!    - Propagates loop/branch guard facts (`cf.cond_br` on `arith.cmpi`) into single-predecessor
//!      `then`/`else` regions (`while i < a.len { ... }` proves `i < a.len` inside the loop body).
//! 3. **Transitive Bounds Proof & Elimination**:
//!    - Removes every [`MlirOp::AvocetBoundsCheck`] where the environment proves both
//!      `idx >= 0` and `idx < len(base)` (including transitively via `a.len == b.len`).
//!    - Annotates proven length equalities (`avocet.proven_eq_lens`) on each function so
//!      downstream `scf` + `memref` lowering eliminates guards in `avocet.par_map` (`zip_map`).

use std::collections::{HashMap, HashSet, VecDeque};

use crate::dialect::{
    ArithIntBinOp, CmpIPred, MlirAttr, MlirFunc, MlirModule, MlirOp, MlirTerminator,
};

/// Symbolic integer term tracked by `avocet.assume` range propagation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SymTerm {
    Const(i64),
    Var(String),
    Len(String),
}

/// Summary telemetry produced by [`run_contract_range_opt_pass`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ContractOptStats {
    pub assumed_facts: usize,
    pub total_bounds_checks: usize,
    pub eliminated_bounds_checks: usize,
    pub retained_bounds_checks: usize,
    pub proven_len_equalities: usize,
}

impl ContractOptStats {
    /// Returns the fraction of bounds checks statically eliminated (`1.0` when 100% eliminated).
    pub fn elimination_ratio(&self) -> f64 {
        if self.total_bounds_checks == 0 {
            1.0
        } else {
            self.eliminated_bounds_checks as f64 / self.total_bounds_checks as f64
        }
    }
}

/// Symbolic range and equality environment over [`SymTerm`]s.
#[derive(Clone, Debug, Default)]
pub struct RangeEnv {
    eq_edges: HashMap<SymTerm, Vec<SymTerm>>,
    lt_edges: HashMap<SymTerm, Vec<SymTerm>>,
    le_edges: HashMap<SymTerm, Vec<SymTerm>>,
    lower_bounds: HashMap<SymTerm, i64>,
    upper_bounds: HashMap<SymTerm, i64>,
}

impl RangeEnv {
    pub fn add_eq(&mut self, a: SymTerm, b: SymTerm) {
        if a == b {
            return;
        }
        self.eq_edges.entry(a.clone()).or_default().push(b.clone());
        self.eq_edges.entry(b.clone()).or_default().push(a.clone());
        if let SymTerm::Const(c) = b {
            self.add_lower_bound(a.clone(), c);
            self.add_upper_bound(a, c);
        } else if let SymTerm::Const(c) = a {
            self.add_lower_bound(b.clone(), c);
            self.add_upper_bound(b, c);
        }
    }

    pub fn add_lt(&mut self, a: SymTerm, b: SymTerm) {
        self.lt_edges.entry(a.clone()).or_default().push(b.clone());
        if let SymTerm::Const(c) = a {
            self.add_lower_bound(b, c.saturating_add(1));
        } else if let SymTerm::Const(c) = b {
            self.add_upper_bound(a, c.saturating_sub(1));
        }
    }

    pub fn add_le(&mut self, a: SymTerm, b: SymTerm) {
        self.le_edges.entry(a.clone()).or_default().push(b.clone());
        if let SymTerm::Const(c) = a {
            self.add_lower_bound(b, c);
        } else if let SymTerm::Const(c) = b {
            self.add_upper_bound(a, c);
        }
    }

    pub fn add_lower_bound(&mut self, term: SymTerm, lb: i64) {
        let entry = self.lower_bounds.entry(term).or_insert(i64::MIN);
        if lb > *entry {
            *entry = lb;
        }
    }

    pub fn add_upper_bound(&mut self, term: SymTerm, ub: i64) {
        let entry = self.upper_bounds.entry(term).or_insert(i64::MAX);
        if ub < *entry {
            *entry = ub;
        }
    }

    /// Adds a relational predicate `lhs <pred> rhs` to the environment.
    pub fn add_cmp(&mut self, pred: CmpIPred, lhs: SymTerm, rhs: SymTerm) {
        match pred {
            CmpIPred::Eq => self.add_eq(lhs, rhs),
            CmpIPred::Slt => self.add_lt(lhs, rhs),
            CmpIPred::Sle => self.add_le(lhs, rhs),
            CmpIPred::Sgt => self.add_lt(rhs, lhs),
            CmpIPred::Sge => self.add_le(rhs, lhs),
            CmpIPred::Ne => {}
        }
    }

    /// Parses a textual contract expression (supporting `and` conjunctions) into symbolic facts.
    pub fn add_contract_expr(&mut self, expr: &str) -> usize {
        let mut added = 0usize;
        for clause in expr.split(" and ") {
            let trimmed = clause.trim();
            let ops = [
                ("==", CmpIPred::Eq),
                (">=", CmpIPred::Sge),
                ("<=", CmpIPred::Sle),
                (">", CmpIPred::Sgt),
                ("<", CmpIPred::Slt),
            ];
            for (sym, pred) in ops {
                if let Some((l, r)) = trimmed.split_once(sym)
                    && let (Some(lt), Some(rt)) = (parse_sym_term(l), parse_sym_term(r))
                {
                    self.add_cmp(pred, lt, rt);
                    added += 1;
                    break;
                }
            }
        }
        added
    }

    /// Returns all terms transitively equal to `start`.
    pub fn eq_class(&self, start: &SymTerm) -> HashSet<SymTerm> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(start.clone());
        queue.push_back(start.clone());
        while let Some(cur) = queue.pop_front() {
            if let Some(neighbors) = self.eq_edges.get(&cur) {
                for next in neighbors {
                    if visited.insert(next.clone()) {
                        queue.push_back(next.clone());
                    }
                }
            }
        }
        visited
    }

    /// Returns `true` if `term >= 0` is provable in this environment.
    pub fn proves_non_negative(&self, term: &SymTerm) -> bool {
        match term {
            SymTerm::Const(c) => return *c >= 0,
            SymTerm::Len(_) => return true,
            SymTerm::Var(_) => {}
        }

        // BFS backwards over `<=` / `<` / `==` from any non-negative seed (or check lower bounds).
        for eq_t in self.eq_class(term) {
            if matches!(eq_t, SymTerm::Len(_)) {
                return true;
            }
            if let SymTerm::Const(c) = eq_t
                && c >= 0
            {
                return true;
            }
            if self.lower_bounds.get(&eq_t).is_some_and(|&lb| lb >= 0) {
                return true;
            }
        }

        // Check if `0 <= term` or `0 < term` transitively.
        self.proves_le(&SymTerm::Const(0), term)
    }

    /// Returns `true` if `lhs <= rhs` is transitively provable.
    pub fn proves_le(&self, lhs: &SymTerm, rhs: &SymTerm) -> bool {
        if lhs == rhs {
            return true;
        }
        if let (SymTerm::Const(a), SymTerm::Const(b)) = (lhs, rhs) {
            return a <= b;
        }
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(lhs.clone());
        queue.push_back(lhs.clone());
        while let Some(cur) = queue.pop_front() {
            if &cur == rhs {
                return true;
            }
            if let Some(eqs) = self.eq_edges.get(&cur) {
                for next in eqs {
                    if visited.insert(next.clone()) {
                        queue.push_back(next.clone());
                    }
                }
            }
            if let Some(les) = self.le_edges.get(&cur) {
                for next in les {
                    if visited.insert(next.clone()) {
                        queue.push_back(next.clone());
                    }
                }
            }
            if let Some(lts) = self.lt_edges.get(&cur) {
                for next in lts {
                    if visited.insert(next.clone()) {
                        queue.push_back(next.clone());
                    }
                }
            }
        }
        false
    }

    /// Returns `true` if `lhs < rhs` is transitively provable (at least one strict `<` edge).
    pub fn proves_lt(&self, lhs: &SymTerm, rhs: &SymTerm) -> bool {
        if let (SymTerm::Const(a), SymTerm::Const(b)) = (lhs, rhs) {
            return a < b;
        }
        // State = (term, has_seen_strict_edge)
        let mut visited: HashSet<(SymTerm, bool)> = HashSet::new();
        let mut queue: VecDeque<(SymTerm, bool)> = VecDeque::new();
        visited.insert((lhs.clone(), false));
        queue.push_back((lhs.clone(), false));

        while let Some((cur, strict)) = queue.pop_front() {
            if strict && &cur == rhs {
                return true;
            }
            // Constant shortcut: if cur has upper bound `ub` and rhs is `Const(c)` with `ub < c`
            if let SymTerm::Const(c) = rhs
                && self.upper_bounds.get(&cur).is_some_and(|&ub| ub < *c)
            {
                return true;
            }
            // If cur is `Const(a)` and we know `Const(b) < next` with `a <= b`
            if let SymTerm::Const(a) = cur {
                for (k, targets) in &self.lt_edges {
                    if let SymTerm::Const(b) = k
                        && a <= *b
                    {
                        for next in targets {
                            if visited.insert((next.clone(), true)) {
                                queue.push_back((next.clone(), true));
                            }
                        }
                    }
                }
            }
            if let Some(eqs) = self.eq_edges.get(&cur) {
                for next in eqs {
                    if visited.insert((next.clone(), strict)) {
                        queue.push_back((next.clone(), strict));
                    }
                }
            }
            if let Some(les) = self.le_edges.get(&cur) {
                for next in les {
                    if visited.insert((next.clone(), strict)) {
                        queue.push_back((next.clone(), strict));
                    }
                }
            }
            if let Some(lts) = self.lt_edges.get(&cur) {
                for next in lts {
                    if visited.insert((next.clone(), true)) {
                        queue.push_back((next.clone(), true));
                    }
                }
            }
        }
        false
    }

    /// Returns `true` if `0 <= idx < len(base_name)` is statically proven!
    pub fn proves_in_bounds(&self, idx: &SymTerm, base_name: &str) -> bool {
        self.proves_non_negative(idx) && self.proves_lt(idx, &SymTerm::Len(base_name.to_string()))
    }

    /// Collects all distinct proven array length equalities `("a=b")` in deterministic order.
    pub fn proven_len_equalities(&self) -> Vec<String> {
        let mut len_names: Vec<String> = self
            .eq_edges
            .keys()
            .filter_map(|t| match t {
                SymTerm::Len(name) => Some(name.clone()),
                _ => None,
            })
            .collect();
        len_names.sort();
        len_names.dedup();

        let mut pairs = Vec::new();
        for (i, a) in len_names.iter().enumerate() {
            let eqs = self.eq_class(&SymTerm::Len(a.clone()));
            for b in &len_names[i + 1..] {
                if eqs.contains(&SymTerm::Len(b.clone())) {
                    pairs.push(format!("{a}={b}"));
                }
            }
        }
        pairs
    }
}

/// Runs `avocet.assume` symbolic range propagation and eliminates all statically-proven
/// [`MlirOp::AvocetBoundsCheck`] operations across every function in `module`.
pub fn run_contract_range_opt_pass(module: &mut MlirModule) -> ContractOptStats {
    let mut total_stats = ContractOptStats::default();
    for func in &mut module.functions {
        let fstats = optimize_func_contracts(func);
        total_stats.assumed_facts += fstats.assumed_facts;
        total_stats.total_bounds_checks += fstats.total_bounds_checks;
        total_stats.eliminated_bounds_checks += fstats.eliminated_bounds_checks;
        total_stats.retained_bounds_checks += fstats.retained_bounds_checks;
        total_stats.proven_len_equalities += fstats.proven_len_equalities;
    }
    total_stats
}

fn optimize_func_contracts(func: &mut MlirFunc) -> ContractOptStats {
    let mut stats = ContractOptStats::default();
    if func.blocks.is_empty() {
        return stats;
    }
    let redundant = crate::bounds_flow::redundant_checks(func);

    // 1. Build SSA -> SymTerm provenance map across the function.
    let mut ssa_term: HashMap<String, SymTerm> = HashMap::new();
    let mut slot_name: HashMap<String, String> = HashMap::new();
    let mut cmp_producer: HashMap<String, (CmpIPred, SymTerm, SymTerm)> = HashMap::new();

    for p in &func.params {
        if let Some(name) = attr_str(&p.attrs, "avocet.name") {
            ssa_term.insert(p.value.0.clone(), SymTerm::Var(name.to_string()));
        }
    }

    // First scan: discover `avocet.alloca` slots and SSA definitions.
    for bb in &func.blocks {
        for op in &bb.ops {
            record_op_provenance(op, &mut ssa_term, &mut slot_name, &mut cmp_producer);
        }
    }

    // 2. Analyze monotonic non-negative loop induction variables:
    //    If variable `x` is initialized in entry block `bb0` to `c0 >= 0`, and every other store
    //    to `x` adds a positive integer constant (`x = x + k` with `k > 0`), then `x >= c0 >= 0`
    //    holds across the entire function!
    let monotonic_lbs = discover_monotonic_induction_vars(func, &ssa_term, &slot_name);

    // 3. Compute CFG predecessors and dominator tree.
    let n = func.blocks.len();
    let label_to_idx: HashMap<String, usize> = func
        .blocks
        .iter()
        .enumerate()
        .map(|(i, bb)| (bb.label.clone(), i))
        .collect();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        for t in terminator_targets(&bb.terminator) {
            if let Some(&t_idx) = label_to_idx.get(t) {
                preds[t_idx].push(bb_idx);
            }
        }
    }

    let dom = compute_dominators(n, &preds, &func.blocks, &label_to_idx);

    // 4. Collect per-block facts from `avocet.assume` ops and single-predecessor `cf.cond_br` guards.
    let mut block_local_facts: Vec<Vec<(CmpIPred, SymTerm, SymTerm)>> = vec![Vec::new(); n];
    let mut entry_env = RangeEnv::default();
    for (var_name, lb) in monotonic_lbs {
        entry_env.add_lower_bound(SymTerm::Var(var_name), lb);
    }

    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        for op in &bb.ops {
            if let MlirOp::AvocetAssume {
                cond, expr_text, ..
            } = op
            {
                let mut added = 0usize;
                if let Some((pred, l, r)) = cmp_producer.get(&cond.0).cloned() {
                    block_local_facts[bb_idx].push((pred, l, r));
                    added += 1;
                }
                let mut tmp = RangeEnv::default();
                let parsed_count = tmp.add_contract_expr(expr_text);
                if parsed_count > 0 {
                    // Always record text-parsed facts in entry_env if in entry block, or block facts.
                    if bb_idx == 0 {
                        entry_env.add_contract_expr(expr_text);
                    }
                    // Also record parsed facts for dominator propagation.
                    for (pred, l, r) in parse_contract_clauses(expr_text) {
                        block_local_facts[bb_idx].push((pred, l, r));
                    }
                    if added == 0 {
                        added = parsed_count;
                    }
                }
                stats.assumed_facts += added.max(1);
            }
        }

        // Branch guard refinement: if `then_bb` or `else_bb` has ONLY `bb_idx` as predecessor,
        // propagate the branch condition into that target block (e.g. `while i < a.len` body!).
        if let MlirTerminator::CondBr {
            cond,
            then_target,
            else_target,
        } = &bb.terminator
            && let Some((pred, l, r)) = cmp_producer.get(&cond.0).cloned()
        {
            if let Some(&then_idx) = label_to_idx.get(then_target)
                && preds[then_idx].len() == 1
            {
                block_local_facts[then_idx].push((pred, l.clone(), r.clone()));
            }
            if let Some(&else_idx) = label_to_idx.get(else_target)
                && preds[else_idx].len() == 1
            {
                block_local_facts[else_idx].push((negate_cmp_pred(pred), l, r));
            }
        }
    }

    // 5. Build each block's effective `RangeEnv` from all dominating blocks and eliminate proven
    //    `AvocetBoundsCheck` operations!
    for (bb_idx, bb) in func.blocks.iter_mut().enumerate() {
        let mut env = entry_env.clone();
        // Apply facts from all dominating blocks `d in dom[bb_idx]`.
        let mut dom_list: Vec<usize> = dom[bb_idx].iter().copied().collect();
        dom_list.sort_unstable();
        for d in dom_list {
            for (pred, l, r) in &block_local_facts[d] {
                env.add_cmp(*pred, l.clone(), r.clone());
            }
        }

        let mut new_ops = Vec::with_capacity(bb.ops.len());
        for (op_idx, op) in std::mem::take(&mut bb.ops).into_iter().enumerate() {
            if let MlirOp::AvocetBoundsCheck {
                ref base_name,
                ref index,
                ref index_name,
                ..
            } = op
            {
                stats.total_bounds_checks += 1;
                let idx_term = ssa_term
                    .get(&index.0)
                    .cloned()
                    .or_else(|| index_name.as_deref().and_then(parse_sym_term));

                let proven = idx_term
                    .as_ref()
                    .is_some_and(|t| env.proves_in_bounds(t, base_name));

                if proven || redundant.contains(&(bb_idx, op_idx)) {
                    stats.eliminated_bounds_checks += 1;
                    // Proven safe: eliminate bounds check completely!
                    continue;
                }
                stats.retained_bounds_checks += 1;
            }
            new_ops.push(op);
        }
        bb.ops = new_ops;
    }

    // 6. Record proven length equalities and stats attributes on the function for downstream passes.
    let mut fn_entry_env = entry_env;
    for (pred, l, r) in &block_local_facts[0] {
        fn_entry_env.add_cmp(*pred, l.clone(), r.clone());
    }
    let eq_lens = fn_entry_env.proven_len_equalities();
    stats.proven_len_equalities = eq_lens.len();
    if !eq_lens.is_empty() {
        func.attrs.push((
            "avocet.proven_eq_lens".to_string(),
            MlirAttr::StrArray(eq_lens),
        ));
    }
    if stats.total_bounds_checks > 0 {
        func.attrs.push((
            "avocet.bounds_checks_eliminated".to_string(),
            MlirAttr::Int(stats.eliminated_bounds_checks as i64),
        ));
        func.attrs.push((
            "avocet.bounds_checks_retained".to_string(),
            MlirAttr::Int(stats.retained_bounds_checks as i64),
        ));
    }

    stats
}

fn record_op_provenance(
    op: &MlirOp,
    ssa_term: &mut HashMap<String, SymTerm>,
    slot_name: &mut HashMap<String, String>,
    cmp_producer: &mut HashMap<String, (CmpIPred, SymTerm, SymTerm)>,
) {
    match op {
        MlirOp::ConstInt { result, value, .. } | MlirOp::ConstIndex { result, value } => {
            ssa_term.insert(result.0.clone(), SymTerm::Const(*value));
        }
        MlirOp::IndexCast { result, value, .. } => {
            if let Some(t) = ssa_term.get(&value.0).cloned() {
                ssa_term.insert(result.0.clone(), t);
            }
        }
        MlirOp::CmpI {
            result,
            pred,
            lhs,
            rhs,
            ..
        } => {
            if let (Some(lt), Some(rt)) = (ssa_term.get(&lhs.0), ssa_term.get(&rhs.0)) {
                cmp_producer.insert(result.0.clone(), (*pred, lt.clone(), rt.clone()));
            }
        }
        MlirOp::AvocetGeneric {
            op_name,
            result: Some((res, _)),
            operands,
            attrs,
        } => match op_name.as_str() {
            "avocet.alloca" => {
                if let Some(name) = attr_str(attrs, "name") {
                    slot_name.insert(res.0.clone(), name.to_string());
                }
            }
            "avocet.load" => {
                if let Some((slot_ptr, _)) = operands.first()
                    && let Some(name) = slot_name.get(&slot_ptr.0)
                {
                    ssa_term.insert(res.0.clone(), SymTerm::Var(name.clone()));
                }
            }
            "avocet.len" => {
                if let Some(base) = attr_str(attrs, "base") {
                    ssa_term.insert(res.0.clone(), SymTerm::Len(base.to_string()));
                } else if let Some((base_v, _)) = operands.first()
                    && let Some(SymTerm::Var(vname)) = ssa_term.get(&base_v.0)
                {
                    ssa_term.insert(res.0.clone(), SymTerm::Len(vname.clone()));
                }
            }
            "avocet.cast" => {
                if let Some((src, _)) = operands.first()
                    && let Some(t) = ssa_term.get(&src.0).cloned()
                {
                    ssa_term.insert(res.0.clone(), t);
                }
            }
            _ => {}
        },
        _ => {}
    }
}

/// Discovers mutable locals initialized in `bb0` to `c0 >= 0` whose every subsequent write
/// strictly increments them by a positive constant (`x = x + k, k > 0`).
fn discover_monotonic_induction_vars(
    func: &MlirFunc,
    ssa_term: &HashMap<String, SymTerm>,
    slot_name: &HashMap<String, String>,
) -> HashMap<String, i64> {
    // Map SSA value of `arith.addi %lhs, %rhs` -> `(base_var, positive_step)`
    let mut add_increments: HashMap<String, (String, i64)> = HashMap::new();
    for bb in &func.blocks {
        for op in &bb.ops {
            if let MlirOp::ArithIntBin {
                result,
                op: ArithIntBinOp::AddI,
                lhs,
                rhs,
                ..
            } = op
            {
                match (ssa_term.get(&lhs.0), ssa_term.get(&rhs.0)) {
                    (Some(SymTerm::Var(v)), Some(SymTerm::Const(k))) if *k > 0 => {
                        add_increments.insert(result.0.clone(), (v.clone(), *k));
                    }
                    (Some(SymTerm::Const(k)), Some(SymTerm::Var(v))) if *k > 0 => {
                        add_increments.insert(result.0.clone(), (v.clone(), *k));
                    }
                    _ => {}
                }
            }
        }
    }

    let mut init_lb: HashMap<String, i64> = HashMap::new();
    let mut disqualified: HashSet<String> = HashSet::new();

    for (bb_idx, bb) in func.blocks.iter().enumerate() {
        for op in &bb.ops {
            if let MlirOp::AvocetGeneric {
                op_name, operands, ..
            } = op
                && op_name == "avocet.store"
                && operands.len() == 2
                && let Some(vname) = slot_name.get(&operands[1].0.0)
            {
                let val_ssa = &operands[0].0.0;
                if bb_idx == 0 && !init_lb.contains_key(vname) {
                    if let Some(SymTerm::Const(c0)) = ssa_term.get(val_ssa)
                        && *c0 >= 0
                    {
                        init_lb.insert(vname.clone(), *c0);
                    } else {
                        disqualified.insert(vname.clone());
                    }
                } else if let Some((base_v, step)) = add_increments.get(val_ssa)
                    && base_v == vname
                    && *step > 0
                {
                    // Monotonic positive step (`x += k`): preserves lower bound!
                } else {
                    disqualified.insert(vname.clone());
                }
            }
        }
    }

    init_lb.retain(|k, _| !disqualified.contains(k));
    init_lb
}

fn compute_dominators(
    n: usize,
    preds: &[Vec<usize>],
    blocks: &[crate::dialect::MlirBlock],
    label_to_idx: &HashMap<String, usize>,
) -> Vec<HashSet<usize>> {
    let mut reachable = vec![false; n];
    let mut stack = vec![0usize];
    reachable[0] = true;
    while let Some(cur) = stack.pop() {
        for t in terminator_targets(&blocks[cur].terminator) {
            if let Some(&t_idx) = label_to_idx.get(t)
                && !reachable[t_idx]
            {
                reachable[t_idx] = true;
                stack.push(t_idx);
            }
        }
    }

    let all: HashSet<usize> = (0..n).collect();
    let mut dom: Vec<HashSet<usize>> = vec![all; n];
    dom[0] = HashSet::from([0usize]);
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n {
            if !reachable[b] {
                continue;
            }
            let r_preds: Vec<usize> = preds[b].iter().copied().filter(|&p| reachable[p]).collect();
            if r_preds.is_empty() {
                continue;
            }
            let mut new_dom = dom[r_preds[0]].clone();
            for &p in &r_preds[1..] {
                new_dom.retain(|x| dom[p].contains(x));
            }
            new_dom.insert(b);
            if new_dom != dom[b] {
                dom[b] = new_dom;
                changed = true;
            }
        }
    }
    dom
}

fn terminator_targets(term: &MlirTerminator) -> Vec<&str> {
    match term {
        MlirTerminator::Br { target } => vec![target.as_str()],
        MlirTerminator::CondBr {
            then_target,
            else_target,
            ..
        } => vec![then_target.as_str(), else_target.as_str()],
        MlirTerminator::Return { .. } => Vec::new(),
    }
}

fn negate_cmp_pred(pred: CmpIPred) -> CmpIPred {
    match pred {
        CmpIPred::Eq => CmpIPred::Ne,
        CmpIPred::Ne => CmpIPred::Eq,
        CmpIPred::Slt => CmpIPred::Sge,
        CmpIPred::Sle => CmpIPred::Sgt,
        CmpIPred::Sgt => CmpIPred::Sle,
        CmpIPred::Sge => CmpIPred::Slt,
    }
}

fn parse_sym_term(raw: &str) -> Option<SymTerm> {
    let s = raw.trim();
    if s.is_empty() || s.contains(' ') {
        return None;
    }
    if let Ok(v) = s.replace('_', "").parse::<i64>() {
        return Some(SymTerm::Const(v));
    }
    if let Some(arr) = s.strip_suffix(".len")
        && !arr.is_empty()
    {
        return Some(SymTerm::Len(arr.to_string()));
    }
    Some(SymTerm::Var(s.to_string()))
}

fn parse_contract_clauses(expr: &str) -> Vec<(CmpIPred, SymTerm, SymTerm)> {
    let mut out = Vec::new();
    for clause in expr.split(" and ") {
        let trimmed = clause.trim();
        let ops = [
            ("==", CmpIPred::Eq),
            (">=", CmpIPred::Sge),
            ("<=", CmpIPred::Sle),
            (">", CmpIPred::Sgt),
            ("<", CmpIPred::Slt),
        ];
        for (sym, pred) in ops {
            if let Some((l, r)) = trimmed.split_once(sym)
                && let (Some(lt), Some(rt)) = (parse_sym_term(l), parse_sym_term(r))
            {
                out.push((pred, lt, rt));
                break;
            }
        }
    }
    out
}

fn attr_str<'a>(attrs: &'a [(String, MlirAttr)], key: &str) -> Option<&'a str> {
    attrs.iter().find_map(|(k, v)| match v {
        MlirAttr::Str(s) if k == key => Some(s.as_str()),
        _ => None,
    })
}
