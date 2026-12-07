//! Salsa-backed multi-module incremental compilation cache with function-level Cranelift
//! selective recompilation (Week 24).
//!
//! ## Pipeline
//!
//! 1. Each `.avo` file is a `salsa::input` (`avocet_hir::SourceModule`).
//! 2. `avocet_hir::module_interface` and `avocet_hir::module_export` act as span-free, body-free
//!    **early-cutoff barriers**: editing a function body inside module `M` never invalidates HIR
//!    or MIR queries of downstream modules importing `M`.
//! 3. `avocet_mir::lower_module_mir` memoizes per-module CFG/MVS/Perceus MIR and computes
//!    span-independent per-function structural fingerprints (`FnMirFingerprint`).
//! 4. `IncrementalProject` caches compiled Cranelift `.o`/`.obj` bytes per `(module, symbol_key)`
//!    keyed by `mir_hash`, recompiling **only** the modified function(s).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use avocet_diag::Diagnostic;
use avocet_hir::{ProjectDeps, SourceModule, hir_incremental_stats};
use avocet_mir::{lower_module_mir, mir_incremental_stats};
use salsa::Setter;

use crate::aot::compile_single_unit_object;

struct CachedFnUnit {
    mir_hash: u64,
    object_bytes: Vec<u8>,
}

struct ModuleEntry {
    name: String,
    source: SourceModule,
    deps: ProjectDeps,
    line_count: usize,
    last_mir_ptr: Option<usize>,
    last_fn_count: usize,
}

/// Detailed telemetry from one full or incremental [`IncrementalProject::rebuild`] pass.
#[derive(Clone, Debug)]
pub struct IncrementalBuildReport {
    pub total_lines: usize,
    pub total_modules: usize,
    pub total_functions: usize,
    pub modules_reparsed: u64,
    pub modules_rechecked_hir: u64,
    pub modules_relowered_mir: u64,
    pub functions_recompiled: usize,
    pub functions_cached: usize,
    pub total_object_bytes: usize,
    pub frontend_ms: f64,
    pub codegen_ms: f64,
    pub total_ms: f64,
    pub diagnostics: Vec<Diagnostic>,
}

impl IncrementalBuildReport {
    pub fn has_errors(&self) -> bool {
        !self.diagnostics.is_empty()
    }
}

/// Multi-module incremental Avocet project compiler backed by `salsa` 0.18 + Cranelift AOT.
pub struct IncrementalProject {
    db: salsa::DatabaseImpl,
    modules: Vec<ModuleEntry>,
    by_name: HashMap<String, usize>,
    fn_cache: HashMap<(String, String), CachedFnUnit>,
}

impl Default for IncrementalProject {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalProject {
    /// Creates an empty incremental project with a fresh `salsa` database.
    pub fn new() -> Self {
        Self {
            db: salsa::DatabaseImpl::default(),
            modules: Vec::new(),
            by_name: HashMap::new(),
            fn_cache: HashMap::new(),
        }
    }

    /// Registers a `.avo` module in the incremental project.
    pub fn add_module(
        &mut self,
        module_name: impl Into<String>,
        path: impl Into<String>,
        text: impl Into<String>,
    ) {
        let name = module_name.into();
        let path_s = path.into();
        let text_s = text.into();
        let line_count = text_s.lines().count();
        let source = SourceModule::new(&self.db, name.clone(), path_s, text_s);
        let deps = ProjectDeps::new(&self.db, Vec::new());
        let idx = self.modules.len();
        self.modules.push(ModuleEntry {
            name: name.clone(),
            source,
            deps,
            line_count,
            last_mir_ptr: None,
            last_fn_count: 0,
        });
        self.by_name.insert(name, idx);
    }

    /// Declares direct module imports for `module_name` (used to wire cross-module `salsa` deps).
    pub fn set_dependencies(&mut self, module_name: &str, dep_names: &[&str]) {
        let Some(&idx) = self.by_name.get(module_name) else {
            return;
        };
        let dep_sources: Vec<SourceModule> = dep_names
            .iter()
            .filter_map(|d| self.by_name.get(*d).map(|&di| self.modules[di].source))
            .collect();
        let deps_input = self.modules[idx].deps;
        deps_input.set_deps(&mut self.db).to(dep_sources);
    }

    /// Updates a single module's source text in-place inside `salsa`, triggering fine-grained
    /// incremental invalidation on the next [`Self::rebuild`].
    pub fn update_module(&mut self, module_name: &str, new_text: impl Into<String>) {
        let Some(&idx) = self.by_name.get(module_name) else {
            return;
        };
        let text_s = new_text.into();
        self.modules[idx].line_count = text_s.lines().count();
        let src = self.modules[idx].source;
        src.set_text(&mut self.db).to(text_s);
    }

    /// Returns the total line count across all registered modules.
    pub fn total_lines(&self) -> usize {
        self.modules.iter().map(|m| m.line_count).sum()
    }

    /// Returns the cached compiled `.o`/`.obj` bytes for `(module_name, symbol_key)`, if present.
    pub fn cached_object_bytes(&self, module_name: &str, symbol_key: &str) -> Option<&[u8]> {
        self.fn_cache
            .get(&(module_name.to_string(), symbol_key.to_string()))
            .map(|c| c.object_bytes.as_slice())
    }

    /// Runs a full or incremental rebuild across all modules, recompiling ONLY functions whose
    /// span-free structural MIR fingerprint changed.
    pub fn rebuild(&mut self) -> Result<IncrementalBuildReport, String> {
        let total_start = Instant::now();
        let hir_before = hir_incremental_stats();
        let mir_before = mir_incremental_stats();

        let mut diagnostics = Vec::new();
        let mut total_functions = 0usize;
        let mut functions_recompiled = 0usize;
        let mut functions_cached = 0usize;
        let mut frontend_ms = 0.0;
        let mut codegen_ms = 0.0;

        for idx in 0..self.modules.len() {
            let mod_name = self.modules[idx].name.clone();
            let src = self.modules[idx].source;
            let deps = self.modules[idx].deps;
            let prev_ptr = self.modules[idx].last_mir_ptr;
            let prev_fn_count = self.modules[idx].last_fn_count;

            let t_fe = Instant::now();
            let checked = lower_module_mir(&self.db, src, deps);
            frontend_ms += t_fe.elapsed().as_secs_f64() * 1000.0;

            if !checked.diagnostics.is_empty() {
                diagnostics.extend(checked.diagnostics);
                self.modules[idx].last_mir_ptr = None;
                continue;
            }

            let Some(mir_arc) = checked.program else {
                continue;
            };

            let cur_ptr = Arc::as_ptr(&mir_arc) as usize;
            // O(1) fast path: `salsa` returned the exact memoized `Arc<MirProgram>` unchanged!
            if prev_ptr == Some(cur_ptr) && prev_fn_count > 0 {
                total_functions += prev_fn_count;
                functions_cached += prev_fn_count;
                continue;
            }

            let t_cg = Instant::now();
            let mut live_keys = HashSet::with_capacity(checked.fn_fingerprints.len());
            for fp in &checked.fn_fingerprints {
                total_functions += 1;
                let cache_key = (mod_name.clone(), fp.symbol_key.clone());
                live_keys.insert(fp.symbol_key.clone());

                if let Some(existing) = self.fn_cache.get(&cache_key)
                    && existing.mir_hash == fp.mir_hash
                {
                    functions_cached += 1;
                    continue;
                }

                let obj_bytes = compile_single_unit_object(&mir_arc, &mod_name, fp.loc)?;
                self.fn_cache.insert(
                    cache_key,
                    CachedFnUnit {
                        mir_hash: fp.mir_hash,
                        object_bytes: obj_bytes,
                    },
                );
                functions_recompiled += 1;
            }

            // Evict any functions removed from this module.
            self.fn_cache
                .retain(|(m, sym), _| m != &mod_name || live_keys.contains(sym));

            codegen_ms += t_cg.elapsed().as_secs_f64() * 1000.0;
            self.modules[idx].last_mir_ptr = Some(cur_ptr);
            self.modules[idx].last_fn_count = checked.fn_fingerprints.len();
        }

        let hir_after = hir_incremental_stats();
        let mir_after = mir_incremental_stats();
        let total_object_bytes: usize = self.fn_cache.values().map(|c| c.object_bytes.len()).sum();

        Ok(IncrementalBuildReport {
            total_lines: self.total_lines(),
            total_modules: self.modules.len(),
            total_functions,
            modules_reparsed: hir_after.parse_runs.saturating_sub(hir_before.parse_runs),
            modules_rechecked_hir: hir_after.hir_runs.saturating_sub(hir_before.hir_runs),
            modules_relowered_mir: mir_after.mir_runs.saturating_sub(mir_before.mir_runs),
            functions_recompiled,
            functions_cached,
            total_object_bytes,
            frontend_ms,
            codegen_ms,
            total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
            diagnostics,
        })
    }
}
