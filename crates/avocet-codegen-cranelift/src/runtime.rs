use std::cell::Cell;

use avocet_diag::{
    ByteSpan, ContextSymbol, Diagnostic, SourceFile, build_assertion_violation,
    build_division_by_zero, build_integer_overflow, build_invariant_violation,
    build_postcondition_violation, build_precondition_violation,
};

thread_local! {
    /// Records `(trap_id, call_site_id)` for the first contract/assertion failure in a test run.
    static ACTIVE_TRAP: Cell<Option<(u32, i32)>> = const { Cell::new(None) };
    /// Tracks the active call-site ID immediately prior to a user function call.
    static CURRENT_CALL_SITE: Cell<i32> = const { Cell::new(-1) };
}

pub(crate) fn clear_trap_state() {
    ACTIVE_TRAP.with(|cell| cell.set(None));
    CURRENT_CALL_SITE.with(|cell| cell.set(-1));
}

pub(crate) fn take_trap() -> Option<(u32, Option<u32>)> {
    ACTIVE_TRAP.with(|cell| {
        cell.take().map(|(trap_id, call_site)| {
            let cs = if call_site >= 0 {
                Some(call_site as u32)
            } else {
                None
            };
            (trap_id, cs)
        })
    })
}

/// Called from JIT-compiled code just before invoking a user function.
pub(crate) extern "C" fn avocet_rt_set_call_site(call_site_id: i64) {
    CURRENT_CALL_SITE.with(|cell| cell.set(call_site_id as i32));
}

/// Called from JIT-compiled code when a `requires`, `ensures`, or `assert` fails.
pub(crate) extern "C" fn avocet_rt_trap(trap_id: i64) {
    ACTIVE_TRAP.with(|cell| {
        if cell.get().is_none() {
            let cs = CURRENT_CALL_SITE.with(Cell::get);
            cell.set(Some((trap_id as u32, cs)));
        }
    });
}

/// Called from JIT-compiled code after a user function call to unwind cleanly on trap.
pub(crate) extern "C" fn avocet_rt_has_trap() -> i64 {
    ACTIVE_TRAP.with(|cell| i64::from(cell.get().is_some()))
}

pub(crate) extern "C" fn take_task_trap() -> u64 {
    ACTIVE_TRAP.with(|cell| {
        cell.take().map_or(0, |(trap, site)| {
            ((u64::from(trap) + 1) << 32) | u64::from(site as u32)
        })
    })
}

pub(crate) extern "C" fn restore_task_trap(word: u64) {
    if word != 0 {
        ACTIVE_TRAP.with(|cell| {
            if cell.get().is_none() {
                cell.set(Some((((word >> 32) - 1) as u32, word as i32)));
            }
        });
    }
}

#[derive(Clone, Debug)]
pub(crate) enum TrapEntry {
    Precondition {
        fn_name: String,
        contract_text: String,
        contract_span: ByteSpan,
        callee_symbol: ContextSymbol,
    },
    Postcondition {
        fn_name: String,
        contract_text: String,
        contract_span: ByteSpan,
        fn_span: ByteSpan,
        fn_symbol: ContextSymbol,
    },
    Assertion {
        test_name: String,
        assert_span: ByteSpan,
        message: Option<String>,
    },
    /// Integer `/` or `%` (or `/=`) with a zero divisor; `span` covers the divisor.
    DivisionByZero { span: ByteSpan },
    /// Arithmetic on a sized integer type (`u8`, `i32`, …) whose result left its range;
    /// `span` covers the operation.
    IntegerOverflow { span: ByteSpan, ty: String },
    /// A struct `invariant` that was false at a construct, field-assign or method-exit site.
    Invariant {
        type_name: String,
        invariant_text: String,
        invariant_span: ByteSpan,
        site_span: ByteSpan,
        phase: String,
    },
}

#[derive(Default)]
pub(crate) struct TrapTable {
    traps: Vec<TrapEntry>,
    trap_modules: Vec<usize>,
    call_sites: Vec<ByteSpan>,
    call_site_modules: Vec<usize>,
    current_module: usize,
}

impl TrapTable {
    pub(crate) fn aot_operand(&self, id: u32) -> i64 {
        use avocet_rt::aot::AotTrapKind;
        match &self.traps[id as usize] {
            TrapEntry::DivisionByZero { .. } => AotTrapKind::DivisionByZero.with_id(id),
            TrapEntry::IntegerOverflow { .. } => AotTrapKind::IntegerOverflow.with_id(id),
            TrapEntry::Invariant { .. } => AotTrapKind::Invariant.with_id(id),
            _ => i64::from(id),
        }
    }

    pub(crate) fn set_current_module(&mut self, module_idx: usize) {
        self.current_module = module_idx;
    }

    pub(crate) fn register_call_site(&mut self, span: ByteSpan) -> u32 {
        let id = self.call_sites.len() as u32;
        self.call_sites.push(span);
        self.call_site_modules.push(self.current_module);
        id
    }

    pub(crate) fn register_precondition(
        &mut self,
        fn_name: String,
        contract_text: String,
        contract_span: ByteSpan,
        callee_symbol: ContextSymbol,
    ) -> u32 {
        let id = self.traps.len() as u32;
        self.traps.push(TrapEntry::Precondition {
            fn_name,
            contract_text,
            contract_span,
            callee_symbol,
        });
        self.trap_modules.push(self.current_module);
        id
    }

    pub(crate) fn register_postcondition(
        &mut self,
        fn_name: String,
        contract_text: String,
        contract_span: ByteSpan,
        fn_span: ByteSpan,
        fn_symbol: ContextSymbol,
    ) -> u32 {
        let id = self.traps.len() as u32;
        self.traps.push(TrapEntry::Postcondition {
            fn_name,
            contract_text,
            contract_span,
            fn_span,
            fn_symbol,
        });
        self.trap_modules.push(self.current_module);
        id
    }

    pub(crate) fn register_assertion(
        &mut self,
        test_name: String,
        assert_span: ByteSpan,
        message: Option<String>,
    ) -> u32 {
        let id = self.traps.len() as u32;
        self.traps.push(TrapEntry::Assertion {
            test_name,
            assert_span,
            message,
        });
        self.trap_modules.push(self.current_module);
        id
    }

    pub(crate) fn register_division_by_zero(&mut self, span: ByteSpan) -> u32 {
        let id = self.traps.len() as u32;
        self.traps.push(TrapEntry::DivisionByZero { span });
        self.trap_modules.push(self.current_module);
        id
    }

    pub(crate) fn register_integer_overflow(&mut self, span: ByteSpan, ty: String) -> u32 {
        let id = self.traps.len() as u32;
        self.traps.push(TrapEntry::IntegerOverflow { span, ty });
        self.trap_modules.push(self.current_module);
        id
    }

    pub(crate) fn register_invariant(
        &mut self,
        type_name: String,
        invariant_text: String,
        invariant_span: ByteSpan,
        site_span: ByteSpan,
        phase: String,
    ) -> u32 {
        let id = self.traps.len() as u32;
        self.traps.push(TrapEntry::Invariant {
            type_name,
            invariant_text,
            invariant_span,
            site_span,
            phase,
        });
        self.trap_modules.push(self.current_module);
        id
    }

    pub(crate) fn to_diagnostic(
        &self,
        source: &SourceFile,
        trap_id: u32,
        call_site_id: Option<u32>,
    ) -> Diagnostic {
        match &self.traps[trap_id as usize] {
            TrapEntry::Precondition {
                fn_name,
                contract_text,
                contract_span,
                callee_symbol,
            } => {
                let call_span =
                    call_site_id.and_then(|id| self.call_sites.get(id as usize).copied());
                build_precondition_violation(
                    source,
                    fn_name,
                    contract_text,
                    *contract_span,
                    call_span,
                    callee_symbol.clone(),
                )
            }
            TrapEntry::Postcondition {
                fn_name,
                contract_text,
                contract_span,
                fn_span,
                fn_symbol,
            } => build_postcondition_violation(
                source,
                fn_name,
                contract_text,
                *contract_span,
                *fn_span,
                fn_symbol.clone(),
            ),
            TrapEntry::Assertion {
                test_name,
                assert_span,
                message,
            } => build_assertion_violation(source, test_name, *assert_span, message.as_deref()),
            TrapEntry::DivisionByZero { span } => build_division_by_zero(source, *span),
            TrapEntry::IntegerOverflow { span, ty } => build_integer_overflow(source, *span, ty),
            TrapEntry::Invariant {
                type_name,
                invariant_text,
                invariant_span,
                site_span,
                phase,
            } => build_invariant_violation(
                source,
                type_name,
                invariant_text,
                *invariant_span,
                Some(*site_span),
                phase,
            ),
        }
    }

    pub(crate) fn to_diagnostic_multi(
        &self,
        sources: &[&SourceFile],
        trap_id: u32,
        call_site_id: Option<u32>,
    ) -> Diagnostic {
        let trap_mod = self
            .trap_modules
            .get(trap_id as usize)
            .copied()
            .unwrap_or(0);
        let source = sources[trap_mod.min(sources.len().saturating_sub(1))];
        let same_mod_call_site = call_site_id.filter(|&id| {
            self.call_site_modules
                .get(id as usize)
                .copied()
                .unwrap_or(usize::MAX)
                == trap_mod
        });
        self.to_diagnostic(source, trap_id, same_mod_call_site)
    }
}
