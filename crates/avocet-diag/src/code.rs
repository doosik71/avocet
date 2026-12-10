use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ai_json::Severity;

/// Canonical Avocet diagnostic code registry.
///
/// - `E1xxx`: Lexical & syntax errors (including forbidden patterns)
/// - `E2xxx`: Memory / MVS aliasing (`E2041`) & mutability (`E2042`)
/// - `E3xxx`: Contract and runtime-check violations (`E3012`, `E3013`, `E3014`, `E3020`, `E3021`, `E3099`)
/// - `E4xxx`: Type system errors
/// - `E5xxx`: GPU / parallel kernel safety (`E5010`)
/// - `E6xxx` / `W6xxx`: FFI safety rules
/// - `W9xxx`: MCP guardrails (`W9001`)
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    // E1xxx: Lexical & Syntax
    E1001,
    E1002,
    E1003,
    E1004,
    E1005,
    E1010,
    E1011,
    E1012,
    E1013,
    E1014,
    E1015,
    E1016,
    E1020,
    E1021,
    E1022,
    E1023,
    E1024,
    E1025,
    E1026,
    E1027,
    E1028,
    E1029,
    E1030,

    // E2xxx: Memory & Mutability
    E2041,
    E2042,
    E2043,
    E2044,

    // E3xxx: Contracts & Assertions
    E3012,
    E3013,
    E3014,
    E3020,
    E3021,
    E3099,

    // E4xxx: Type Checker & Name Resolution
    E4001,
    E4002,
    E4003,
    E4004,
    E4005,
    E4006,
    E4007,
    E4008,
    E4009,
    E4010,
    E4011,
    E4012,
    W4013,
    E4014,
    /// `return` or `?` inside a closure passed to a built-in collection method.
    E4015,
    /// Malformed interpolation format spec, or one that does not fit the value's type.
    E4016,
    E4017,
    E4018,
    W4019,

    // E5xxx: GPU / Parallel
    E5010,
    /// Repeated GPU readback and upload of the same buffer.
    W5011,

    // E6xxx / W6xxx: FFI
    E6010,
    E6022,
    W6030,

    // W9xxx: MCP Guardrails
    W9001,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::E1001 => "E1001",
            Self::E1002 => "E1002",
            Self::E1003 => "E1003",
            Self::E1004 => "E1004",
            Self::E1005 => "E1005",
            Self::E1010 => "E1010",
            Self::E1011 => "E1011",
            Self::E1012 => "E1012",
            Self::E1013 => "E1013",
            Self::E1014 => "E1014",
            Self::E1015 => "E1015",
            Self::E1016 => "E1016",
            Self::E1020 => "E1020",
            Self::E1021 => "E1021",
            Self::E1022 => "E1022",
            Self::E1023 => "E1023",
            Self::E1024 => "E1024",
            Self::E1025 => "E1025",
            Self::E1026 => "E1026",
            Self::E1027 => "E1027",
            Self::E1028 => "E1028",
            Self::E1029 => "E1029",
            Self::E1030 => "E1030",
            Self::E2041 => "E2041",
            Self::E2042 => "E2042",
            Self::E2043 => "E2043",
            Self::E2044 => "E2044",
            Self::E3012 => "E3012",
            Self::E3013 => "E3013",
            Self::E3014 => "E3014",
            Self::E3020 => "E3020",
            Self::E3021 => "E3021",
            Self::E3099 => "E3099",
            Self::E4001 => "E4001",
            Self::E4002 => "E4002",
            Self::E4003 => "E4003",
            Self::E4004 => "E4004",
            Self::E4005 => "E4005",
            Self::E4006 => "E4006",
            Self::E4007 => "E4007",
            Self::E4008 => "E4008",
            Self::E4009 => "E4009",
            Self::E4010 => "E4010",
            Self::E4011 => "E4011",
            Self::E4012 => "E4012",
            Self::W4013 => "W4013",
            Self::E4014 => "E4014",
            Self::E4015 => "E4015",
            Self::E4016 => "E4016",
            Self::E4017 => "E4017",
            Self::E4018 => "E4018",
            Self::W4019 => "W4019",
            Self::E5010 => "E5010",
            Self::E6010 => "E6010",
            Self::E6022 => "E6022",
            Self::W6030 => "W6030",
            Self::W5011 => "W5011",
            Self::W9001 => "W9001",
        }
    }

    pub const fn severity(self) -> Severity {
        match self {
            Self::W4013 | Self::W4019 | Self::W5011 | Self::W6030 | Self::W9001 => {
                Severity::Warning
            }
            _ => Severity::Error,
        }
    }

    pub const fn category(self) -> &'static str {
        match self {
            Self::E1001 | Self::E1002 | Self::E1003 | Self::E1004 | Self::E1005 => "lexical_error",
            Self::E1010
            | Self::E1011
            | Self::E1012
            | Self::E1013
            | Self::E1014
            | Self::E1015
            | Self::E1016 => "forbidden_syntax",
            Self::E1020
            | Self::E1021
            | Self::E1022
            | Self::E1023
            | Self::E1024
            | Self::E1025
            | Self::E1026
            | Self::E1027
            | Self::E1028
            | Self::E1029
            | Self::E1030 => "syntax_error",
            Self::E2041 => "aliasing_violation",
            Self::E2042 => "immutability_violation",
            Self::E2043 => "second_class_reference_escape",
            Self::E2044 => "orphan_task_escape",
            Self::E3012 => "contract_unmet",
            Self::E3013 => "postcondition_failed",
            Self::E3014 => "invariant_violated",
            Self::E3020 => "division_by_zero",
            Self::E3021 => "integer_overflow",
            Self::E3099 => "assertion_failed",
            Self::E4001 => "type_mismatch",
            Self::E4002 => "undefined_symbol",
            Self::E4003 => "arity_mismatch",
            Self::E4004 => "duplicate_definition",
            Self::E4005 => "not_callable",
            Self::E4006 => "missing_return",
            Self::E4007 => "non_const_expression",
            Self::E4008 => "unknown_member",
            Self::E4009 => "missing_field",
            Self::E4010 => "missing_trait_method",
            Self::E4011 => "private_symbol",
            Self::E4012 => "non_exhaustive_match",
            Self::W4013 => "unreachable_match_arm",
            Self::E4014 => "trait_bound_unsatisfied",
            Self::E4015 => "closure_control_flow",
            Self::E4016 => "invalid_format_spec",
            Self::E4017 => "not_yet_compiled",
            Self::E4018 => "await_outside_async",
            Self::W4019 => "tree_heap_body",
            Self::E5010 => "dynamic_rc_in_kernel",
            Self::E6010 => "ffi_view_escape",
            Self::E6022 => "ffi_unchecked_null",
            Self::W6030 => "ffi_missing_defer",
            Self::W5011 => "hal_transfer_ping_pong",
            Self::W9001 => "contract_weakened",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
