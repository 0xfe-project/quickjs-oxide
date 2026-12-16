/// Read `REFERENCE_ORACLE`, or print the standard skip line and return from the
/// enclosing test. The arguments format the skipped comparison's label.
macro_rules! require_reference_oracle {
    ($($label:tt)+) => {
        match std::env::var_os("REFERENCE_ORACLE") {
            Some(oracle) => oracle,
            None => {
                eprintln!(
                    "SKIP {}: set REFERENCE_ORACLE to upstream qjs",
                    format_args!($($label)+)
                );
                return;
            }
        }
    };
}

/// [`require_reference_oracle`] for comparisons that name the pinned upstream qjs.
macro_rules! require_pinned_reference_oracle {
    ($($label:tt)+) => {
        match std::env::var_os("REFERENCE_ORACLE") {
            Some(oracle) => oracle,
            None => {
                eprintln!(
                    "SKIP {}: set REFERENCE_ORACLE to pinned upstream qjs",
                    format_args!($($label)+)
                );
                return;
            }
        }
    };
}

pub(crate) mod grouped_case_oracle;
pub(crate) mod js_cases;
pub(crate) mod object_graph_observation;
pub(crate) mod oracle_cases;
pub(crate) mod primitive_probe;
pub(crate) mod reference_argv_completion_oracle;
pub(crate) mod reference_array_completion_oracle;
pub(crate) mod reference_control_value_oracle;
pub(crate) mod reference_indexed_oracle;
pub(crate) mod reference_object_pattern_oracle;
pub(crate) mod reference_oracle;
pub(crate) mod reference_plain_eval_oracle;
pub(crate) mod reference_program_property_oracle;
pub(crate) mod reference_raw_source_oracle;
pub(crate) mod reference_string_result_oracle;
pub(crate) mod reference_syntax_diagnostic_oracle;
pub(crate) mod reference_typed_array_oracle;
pub(crate) mod regexp_probe_oracle;
pub(crate) mod runtime_completion_oracle;
pub(crate) mod runtime_observation;
pub(crate) mod string_value_cases;
