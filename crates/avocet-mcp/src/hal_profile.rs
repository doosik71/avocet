use avocet_diag::{
    AiJsonReport, ContextSymbol, Diagnostic, DiagnosticSpan, ErrorCode, Patch, SpanRole,
};
use avocet_hal::trace::{EVENT, TraceEvent};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Default, Serialize)]
struct Totals {
    events: usize,
    h2d_bytes: usize,
    d2h_bytes: usize,
    elapsed_us: u64,
    fallbacks: BTreeMap<String, usize>,
}

pub(crate) fn profile(args: Value) -> Result<Value, String> {
    let trace = args
        .get("trace")
        .and_then(Value::as_str)
        .ok_or("Expected a string argument 'trace'")?;
    if trace.len() > 8 * 1024 * 1024 {
        return Err("HAL trace exceeds 8 MiB".into());
    }
    let mut rows = Vec::new();
    for (line_no, line) in trace.lines().enumerate() {
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(err) if line.trim_start().starts_with('{') && line.contains(EVENT) => {
                return Err(format!(
                    "Invalid HAL trace JSON at line {}: {err}",
                    line_no + 1
                ));
            }
            Err(_) => continue,
        };
        if value.get("event").and_then(Value::as_str) != Some(EVENT) {
            continue;
        }
        let row: TraceEvent = serde_json::from_value(value)
            .map_err(|err| format!("Invalid HAL trace event at line {}: {err}", line_no + 1))?;
        if row.version != 1 {
            return Err(format!("Unsupported HAL trace version {}", row.version));
        }
        rows.push((line_no + 1, row));
    }
    if rows.is_empty() {
        return Err("No Avocet HAL trace events found".into());
    }

    let mut totals: BTreeMap<&str, Totals> = BTreeMap::new();
    let mut producers = HashMap::new();
    let mut round_trips = BTreeMap::new();
    for (line, row) in &rows {
        let total = totals.entry(&row.backend).or_default();
        total.events += 1;
        total.h2d_bytes = total.h2d_bytes.saturating_add(row.h2d_bytes);
        total.d2h_bytes = total.d2h_bytes.saturating_add(row.d2h_bytes);
        total.elapsed_us = total.elapsed_us.saturating_add(row.elapsed_us);
        if let Some(reason) = &row.fallback_reason {
            *total.fallbacks.entry(reason.clone()).or_default() += 1;
        }
        if row.outcome == "gpu" && row.h2d_bytes != 0 {
            let uploads = row.uploaded_inputs.as_deref().unwrap_or(&row.inputs);
            for (i, &id) in uploads.iter().enumerate() {
                if !uploads[..i].contains(&id)
                    && let Some(&producer) = producers.get(&(row.pid, id))
                {
                    let (count, _) = round_trips
                        .entry((producer, site(row)))
                        .or_insert((0usize, *line));
                    *count += 1;
                }
            }
        }
        if row.outcome == "gpu"
            && row.d2h_bytes != 0
            && let Some(id) = row.output
        {
            producers.insert((row.pid, id), site(row));
        }
    }
    let diagnostics = round_trips.into_iter().map(|(((producer_module, producer_kernel, _), (module, kernel, span)), (count, line))| {
        let source = span.map_or_else(String::new, |[start, end]| format!(" (bytes {start}..{end})"));
        Diagnostic::builder(ErrorCode::W5011, format!(
            "{count} GPU readback and re-upload(s) from {producer_module}::{producer_kernel} into {module}::{kernel}{source}"
        ))
        .with_span(DiagnosticSpan {
            role: SpanRole::Primary, file: "hal-trace.jsonl".into(), line, col_start: 1, col_end: 2,
            snippet: None, label: Some("first matching GPU upload in the supplied trace".into()),
        })
        .with_context_symbol(ContextSymbol { name: format!("{module}::{kernel}"), signature: kernel.into(), contracts: Vec::new() })
        .with_patch(Patch {
            patch_id: String::new(),
            title: "Avoid rematerializing the intermediate list".into(),
            strategy: "keep_intermediate_on_device".into(),
            confidence: 0.9,
            safe_auto_apply: false,
            hint: Some("Review host reads, writes, and other uses of the intermediate. If it is consumed only by the next element-wise operation, compose the two operations in one std.par closure. For Python consumers, keep the intermediate in the same device framework until a host result is needed.".into()),
            edits: Vec::new(),
        })
        .build()
    }).collect();
    Ok(
        json!({ "events": rows.len(), "backends": totals, "report": AiJsonReport::from_diagnostics(diagnostics) }),
    )
}

fn site(row: &TraceEvent) -> (&str, &str, Option<[usize; 2]>) {
    (&row.module, &row.kernel, row.source_span)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(pid: u32, kernel: &str, inputs: &[u64], output: Option<u64>) -> String {
        serde_json::to_string(&TraceEvent {
            event: EVENT.into(),
            version: 1,
            pid,
            operation: "dispatch".into(),
            module: "example".into(),
            kernel: kernel.into(),
            source_span: Some([5, 12]),
            backend: "cuda".into(),
            outcome: "gpu".into(),
            fallback_reason: None,
            elements: 2,
            h2d_bytes: 8,
            d2h_bytes: 8,
            elapsed_us: 3,
            inputs: inputs.to_vec(),
            uploaded_inputs: None,
            output,
        })
        .unwrap()
    }

    #[test]
    fn profiler_correlates_buffer_ids_within_one_process() {
        let trace = [
            "ordinary stderr line".into(),
            event(10, "produce", &[], Some(7)),
            event(11, "unrelated", &[7], None),
            event(10, "consume", &[7, 7], Some(8)),
        ]
        .join("\n");
        let result = profile(json!({"trace":trace})).unwrap();
        assert_eq!(result["events"], 3);
        assert_eq!(result["backends"]["cuda"]["h2d_bytes"], 24);
        let diagnostics = result["report"]["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0]["code"], "W5011");
        assert_eq!(diagnostics[0]["spans"][0]["line"], 4);
        assert_eq!(diagnostics[0]["patches"][0]["safe_auto_apply"], false);
        assert!(
            diagnostics[0]["message"]
                .as_str()
                .unwrap()
                .starts_with("1 GPU readback")
        );
    }

    #[test]
    fn profiler_distinguishes_resident_inputs_from_actual_uploads() {
        let mut consumer: Value =
            serde_json::from_str(&event(10, "consume", &[7, 8], None)).unwrap();
        consumer["uploaded_inputs"] = json!([8]);
        let trace = format!("{}\n{consumer}", event(10, "produce", &[], Some(7)));
        let result = profile(json!({"trace":trace})).unwrap();
        assert_eq!(result["report"]["diagnostics"], json!([]));
    }
}
