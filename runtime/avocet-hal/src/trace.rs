use crate::HalError;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::OnceLock;
use std::time::Instant;

pub const EVENT: &str = "avocet_hal";

#[derive(Debug, Deserialize, Serialize)]
pub struct TraceEvent {
    pub event: String,
    pub version: u32,
    pub pid: u32,
    pub operation: String,
    pub module: String,
    pub kernel: String,
    pub source_span: Option<[usize; 2]>,
    pub backend: String,
    pub outcome: String,
    pub fallback_reason: Option<String>,
    pub elements: usize,
    pub h2d_bytes: usize,
    pub d2h_bytes: usize,
    pub elapsed_us: u64,
    pub inputs: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_inputs: Option<Vec<u64>>,
    pub output: Option<u64>,
}

pub struct Invocation {
    row: TraceEvent,
    start: Instant,
}

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("AVOCET_HAL_TRACE").is_some_and(|v| v == "1"))
}

impl Invocation {
    pub fn new(
        operation: &str,
        module: &str,
        kernel: &str,
        source_span: Option<[usize; 2]>,
    ) -> Option<Self> {
        enabled().then(|| Self {
            start: Instant::now(),
            row: TraceEvent {
                event: EVENT.into(),
                version: 1,
                pid: std::process::id(),
                operation: operation.into(),
                module: module.into(),
                kernel: kernel.into(),
                source_span,
                backend: "cpu".into(),
                outcome: "cpu".into(),
                fallback_reason: None,
                elements: 0,
                h2d_bytes: 0,
                d2h_bytes: 0,
                elapsed_us: 0,
                inputs: Vec::new(),
                uploaded_inputs: None,
                output: None,
            },
        })
    }

    pub fn inputs(&mut self, ids: impl IntoIterator<Item = u64>) {
        self.row
            .inputs
            .extend(ids.into_iter().filter(|&id| id != 0));
    }

    pub fn describe(&mut self, backend: crate::Backend, elements: usize) {
        self.row.backend = backend.name().into();
        self.row.elements = elements;
    }

    pub fn transfer(&mut self, h2d: usize, d2h: usize) {
        self.row.h2d_bytes = self.row.h2d_bytes.saturating_add(h2d);
        self.row.d2h_bytes = self.row.d2h_bytes.saturating_add(d2h);
    }

    pub(crate) fn record_input_uploads(&mut self) {
        self.row.uploaded_inputs = Some(Vec::new());
    }

    pub(crate) fn upload_input(&mut self, index: usize, bytes: usize) {
        self.transfer(bytes, 0);
        if let Some(&id) = self.row.inputs.get(index) {
            self.row
                .uploaded_inputs
                .get_or_insert_with(Vec::new)
                .push(id);
        }
    }

    pub(crate) fn cpu(&mut self, reason: &str) {
        self.row.fallback_reason = Some(reason.into());
    }

    pub fn finish(
        mut self,
        gpu: bool,
        output: Option<u64>,
        error: Option<&HalError>,
        strict: bool,
    ) {
        self.row.output = output;
        if gpu {
            self.row.outcome = "gpu".into();
        }
        if let Some(error) = error {
            self.row.outcome = if strict { "error" } else { "cpu" }.into();
            self.row.fallback_reason = Some(
                match error {
                    HalError::Unavailable => "backend_unavailable",
                    HalError::OutOfMemory => "out_of_memory",
                    HalError::InvalidKernel => "invalid_kernel",
                    HalError::Driver(_) => "driver_error",
                }
                .into(),
            );
        }
        self.row.elapsed_us = u64::try_from(self.start.elapsed().as_micros()).unwrap_or(u64::MAX);
        if let Ok(line) = serde_json::to_string(&self.row) {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        }
    }
}
