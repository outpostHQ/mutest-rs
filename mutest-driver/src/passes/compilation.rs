use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustc_feature::UnstableFeatures;
use rustc_interface::{Linker, create_and_enter_global_ctxt, passes, run_compiler};
use rustc_interface::interface::Result as CompilerResult;
use rustc_lint_defs::Level as LintLevel;
use rustc_session::config::{Input, OptLevel, OutputFilenames};

use crate::config::Config;
use crate::inject::{inject_runtime_crate_and_deps, inject_test_crate_shim_if_no_target_std};
use crate::passes::base_compiler_config;
use crate::passes::analysis::AnalysisPassResult;
use crate::passes::external_mutant::specialized_crate::SpecializedMutantCrateCompilationResult;

pub struct CompilationPassResult {
    pub duration: Duration,
    pub outputs: Arc<OutputFilenames>,
    /// The artifacts of every crate this one was compiled against.
    pub dependencies: Vec<PathBuf>,
}

pub fn run(config: &Config, analysis_pass: &AnalysisPassResult, specialized_external_mutant_crate: Option<&(String, SpecializedMutantCrateCompilationResult)>) -> CompilerResult<CompilationPassResult> {
    let mut compiler_config = base_compiler_config(config);
    compiler_config.input = Input::Str {
        name: analysis_pass.input_file_name.clone(),
        input: analysis_pass.generated_crate_code.to_owned(),
    };

    // The generated crate code relies on the rustc test harness using a custom test runner.
    compiler_config.opts.test = config.opts.crate_kind.provides_tests();
    // The generated crate code uses many unstable and internal features, most of which are emitted by rustc itself.
    compiler_config.opts.unstable_features = UnstableFeatures::Allow;
    // Disable lints on generated crate code.
    compiler_config.opts.lint_cap = Some(LintLevel::Allow);
    // NOTE: From `opt-level=1`, the substitutions of a function share stack slots; debug assertions and overflow checks keep the profile's values.
    compiler_config.opts.optimize = Some(compiler_config.opts.optimize).filter(|&level| level != OptLevel::No).unwrap_or(OptLevel::Less);

    // NOTE: We need to inject a shim for the `test` crate if no `std` is available for the target.
    if config.opts.crate_kind.provides_tests() {
        inject_test_crate_shim_if_no_target_std(config, &mut compiler_config);
    }

    // The generated crate code relies on the `mutest_runtime` crate (and its dependencies), which must be loaded.
    inject_runtime_crate_and_deps(config, &mut compiler_config, specialized_external_mutant_crate);

    let compilation_pass = run_compiler(compiler_config, |compiler| -> CompilerResult<CompilationPassResult> {
        let t_start = Instant::now();

        let sess = &compiler.sess;
        let codegen_backend = &*compiler.codegen_backend;

        let krate = passes::parse(sess);

        let ((linker, outputs, dependencies), incr_comp_session) = create_and_enter_global_ctxt(compiler, krate, |tcx| {
            let _ = tcx.resolver_for_lowering();

            passes::write_dep_info(tcx);

            passes::write_interface(tcx);

            passes::full_analysis(tcx);

            let outputs = tcx.output_filenames(()).clone();
            let dependencies = tcx.crates(()).iter().flat_map(|&cnum| tcx.used_crate_source(cnum).paths().cloned()).collect();
            let linker = Linker::codegen_and_build_linker(tcx, &*compiler.codegen_backend, passes::finish_and_emit_metadata(tcx));

            (linker, outputs, dependencies)
        });

        linker.link(sess, incr_comp_session, codegen_backend);

        Ok(CompilationPassResult {
            duration: t_start.elapsed(),
            outputs,
            dependencies,
        })
    })?;

    Ok(compilation_pass)
}
