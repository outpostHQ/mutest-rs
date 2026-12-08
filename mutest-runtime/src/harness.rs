use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::convert::Infallible;
use std::env;
use std::fmt::{self, Debug};
use std::io;
use std::iter;
use std::path::Path;
use std::process;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use mutest_exit_code as exit_code;

use crate::config::{self, Options};
use crate::detections::{MutationDetectionMatrix, print_mutation_detection_matrix};
use crate::flakiness::{MutationFlakinessMatrix, print_mutation_flakiness_epilogue, print_mutation_flakiness_matrix};
use crate::metadata::{self, ExternalTestsExtra, MetaMutant, Mutant, MutationMeta, MutationParallelism, MutationSafety, StandaloneMutantMeta, SubstLocIdx, SubstMap, SubstMeta, TestSuite};
use crate::journal::{self, WorkerJournal};
use crate::subsumption::{MutationSubsumptionMatrix, print_mutation_subsumption_matrix};
use crate::summary;
use crate::supervisor;
use crate::test_runner::{self, test};
use crate::thread_pool::ThreadPool;
use crate::write::{EvaluationStreamWriter, write_evaluation};

mod alone;
mod profiling;
mod scheduling;
use scheduling::ScheduledMutant;
mod timeouts;
mod unrepeatable;
pub use timeouts::TimeoutReruns;

/// The active substitution map of a meta-mutant program, which keeps the handle in a `static`, or other pinned memory.
/// A read stays valid while another thread swaps the map: it returns the substitution metadata of the old map or the new one.
pub struct ActiveMutantHandle<S: SubstMap>(Cell<S>);

impl<S: SubstMap> ActiveMutantHandle<S> {
    pub const fn empty() -> Self {
        Self(Cell::new(S::EMPTY))
    }

    pub const fn with(v: S) -> Self {
        Self(Cell::new(v))
    }

    /// Inlined even in unoptimized builds, as every substitution point calls it.
    #[inline(always)]
    pub(crate) fn subst_map(self: &'static Self) -> &'static S {
        // SAFETY: We are acquiring a reference to the static memory location backing the handle
        //         and the value is allowed to change before the substitution metadata is read.
        unsafe { &*self.0.as_ptr() }
    }

    /// # Safety
    /// The substitution location index must be valid for the active substitution map. The index is checked anyway: the check costs little, and it stops a wrong index in generated code.
    #[inline(always)]
    pub unsafe fn subst_at_unchecked(self: &'static Self, subst_loc_idx: SubstLocIdx) -> Option<SubstMeta> {
        self.subst_at(subst_loc_idx)
    }

    /// # Safety
    /// The caller must ensure that no other thread is reading from the handle.
    pub(crate) unsafe fn replace(&self, v: Option<S>) {
        self.0.set(v.unwrap_or(S::EMPTY));
    }
}

// SAFETY: While access to the handle data is not synchronized, the handle can only be mutated using
//         unsafe, crate-private functions, see above.
unsafe impl<S: SubstMap> Sync for ActiveMutantHandle<S> {}

impl<S: SubstMap> Debug for ActiveMutantHandle<S> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_tuple("ActiveMutantHandle")
            .field(&format_args!("_"))
            .finish()
    }
}

const ERROR_EXIT_CODE: i32 = 101;

fn make_owned_test_fn(test_fn: &test::TestFn) -> test::TestFn {
    match test_fn {
        test::TestFn::StaticTestFn(f) => test::TestFn::StaticTestFn(*f),
        test::TestFn::StaticBenchFn(f) => test::TestFn::StaticBenchFn(*f),
        _ => panic!("non-static tests passed to mutest_runtime::mutest_main"),
    }
}

fn make_owned_test_def(test: &test::TestDescAndFn) -> test::TestDescAndFn {
    test::TestDescAndFn {
        desc: test.desc.clone(),
        testfn: make_owned_test_fn(&test.testfn),
    }
}

/// The tests to run, without a time limit.
fn runnable_tests(tests: &[test::TestDescAndFn]) -> Vec<test_runner::Test> {
    tests.iter().map(|test| test_runner::Test { desc: test.desc.clone(), test_fn: make_owned_test_fn(&test.testfn), timeout: None, unrepeatable: false }).collect()
}

fn clone_tests<'a>(tests: impl IntoIterator<Item = &'a test_runner::Test>) -> Vec<test_runner::Test> {
    tests.into_iter()
        .map(|test| {
            test_runner::Test {
                desc: test.desc.clone(),
                test_fn: make_owned_test_fn(&test.test_fn),
                timeout: test.timeout,
                unrepeatable: test.unrepeatable,
            }
        })
        .collect()
}

fn is_reachable_test(mutation: &'static MutationMeta, test_desc: &test::TestDesc, external_tests_extra: Option<&ExternalTestsExtra>) -> bool {
    metadata::test_reachability(mutation, test_desc.name.as_slice(), external_tests_extra).is_some()
}

struct ProfiledTest {
    pub test: test::TestDescAndFn,
    pub result: test_runner::TestResult,
    pub exec_time: Option<Duration>,
    pub unrepeatable: bool,
    /// What a failed test printed; empty for a test that passed.
    pub failure_output: Vec<u8>,
}

fn sort_profiled_tests_by_exec_time(profiled_tests: &mut Vec<ProfiledTest>) {
    profiled_tests.sort_by(|a, b| {
        match (a.exec_time, b.exec_time) {
            (Some(exec_time_a), Some(exec_time_b)) => Ord::cmp(&exec_time_a, &exec_time_b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    });
}

/// Runs the tests closest to `mutations` first when the options ask for that order.
fn order_tests(opts: &Options, tests: &mut Vec<test_runner::Test>, external_tests_extra: Option<&ExternalTestsExtra>, mutations: &[&'static MutationMeta]) {
    if let config::TestOrdering::MutationDistance = opts.test_ordering {
        prioritize_tests_by_distance(tests, external_tests_extra, mutations);
    }
}

fn prioritize_tests_by_distance(tests: &mut Vec<test_runner::Test>, external_tests_extra: Option<&ExternalTestsExtra>, mutations: &[&'static MutationMeta]) {
    tests.sort_by(|a, b| {
        let distance_a = mutations.iter().filter_map(|&m| metadata::test_reachability(m, a.desc.name.as_slice(), external_tests_extra)).reduce(Ord::min);
        let distance_b = mutations.iter().filter_map(|&m| metadata::test_reachability(m, b.desc.name.as_slice(), external_tests_extra)).reduce(Ord::min);

        match (distance_a, distance_b) {
            (Some(distance_a), Some(distance_b)) => Ord::cmp(&distance_a, &distance_b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    });
}

fn maximize_mutation_parallelism(tests: &mut Vec<test_runner::Test>, external_tests_extra: Option<&ExternalTestsExtra>, mutations: &[&'static MutationMeta]) {
    let mut parallelized_tests = Vec::<test_runner::Test>::with_capacity(tests.len());

    while !tests.is_empty() {
        for mutation in mutations {
            if let Some(test) = tests.iter()
                .position(|t| is_reachable_test(mutation, &t.desc, external_tests_extra))
                .map(|i| tests.remove(i))
            {
                parallelized_tests.push(test);
            }
        }
    }

    *tests = parallelized_tests;
}

pub enum LingeringTestEvent {
    Completion(test_runner::CompletedTest, &'static MutationMeta),
    Termination(test_runner::RunningTest, &'static MutationMeta),
}

pub struct LingeringTestMonitoringThread {
    running_test_sender: Option<mpsc::Sender<Vec<(test_runner::RunningTest, &'static MutationMeta)>>>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl LingeringTestMonitoringThread {
    pub fn set_up<F: FnMut(LingeringTestEvent) + Send + Clone + 'static>(mut on_lingering_test_event: F) -> Self {
        let (running_test_sender, running_test_receiver) = mpsc::channel::<Vec<(test_runner::RunningTest, &'static MutationMeta)>>();

        struct Sentinel<F: FnMut(LingeringTestEvent) + Send + Clone + 'static> {
            lingering_tests: Vec<(test_runner::RunningTest, &'static MutationMeta)>,
            on_lingering_test_event: F,
        }

        impl<F: FnMut(LingeringTestEvent) + Send + Clone + 'static> Drop for Sentinel<F> {
            fn drop(&mut self) {
                for (lingering_test, mutation) in self.lingering_tests.drain(..) {
                    (self.on_lingering_test_event)(LingeringTestEvent::Termination(lingering_test, mutation));
                }
            }
        }

        let job = move || {
            let mut sentinel = Sentinel {
                lingering_tests: vec![],
                on_lingering_test_event: on_lingering_test_event.clone(),
            };

            loop {
                match running_test_receiver.recv_timeout(Duration::from_millis(5)) {
                    Ok(running_tests) => {
                        sentinel.lingering_tests.extend(running_tests);
                    }

                    Err(mpsc::RecvTimeoutError::Disconnected) => break,

                    // No tests received, continue normally.
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }

                if let Some((completed_running_test, mutation)) = sentinel.lingering_tests.extract_if(.., |(running_test, _)| running_test.join_handle.as_ref().is_some_and(|h| h.is_finished())).next() {
                    let exec_time = completed_running_test.start_time.elapsed();

                    let Some(join_handle) = completed_running_test.join_handle else { unreachable!() };
                    let test_result = match join_handle.join() {
                        Ok(_) => test_runner::TestResult::from_task(completed_running_test.desc.should_panic, Ok(()), completed_running_test.timeout, Some(exec_time)),
                        Err(e) => test_runner::TestResult::from_task(completed_running_test.desc.should_panic, Err(e.as_ref()), completed_running_test.timeout, Some(exec_time)),
                    };

                    // TODO: Retrieve "real" completed test by keeping around the test_rx used to send it, along with the running test.
                    let completed_test = test_runner::CompletedTest {
                        // FIXME: Retrieve real test ID, or use consistent test IDs everywhere.
                        id: test::TestId(0),
                        desc: completed_running_test.desc.clone(),
                        result: test_result,
                        exec_time: Some(exec_time),
                        stdout: vec![],
                    };

                    on_lingering_test_event(LingeringTestEvent::Completion(completed_test, mutation));
                }
            }
        };

        let thread = thread::Builder::new().name("lingering_test_monitoring_thread".to_owned());
        let join_handle = match thread.spawn(job) {
            Ok(join_handle) => join_handle,
            Err(e) => panic!("failed to spawn thread for monitoring lingering tests: {e}"),
        };

        Self { running_test_sender: Some(running_test_sender), join_handle: Some(join_handle) }
    }

    pub fn submit_lingering_tests(&self, lingering_tests: Vec<(test_runner::RunningTest, &'static MutationMeta)>) {
        self.running_test_sender.as_ref().expect("monitor already finished").send(lingering_tests).expect("lingering test monitoring thread crashed");
    }

    fn finish(monitor: Arc<Self>) {
        let mut monitor = Arc::try_unwrap(monitor).unwrap_or_else(|_| panic!("lingering monitor still in use"));
        drop(monitor.running_test_sender.take());
        monitor.join_handle.take().unwrap().join().expect("lingering callbacks failed");
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum MutationTestResult {
    #[default]
    Undetected,
    Detected,
    TimedOut,
    Crashed,
}

#[derive(Default)]
pub struct MutationTestResults {
    pub result: MutationTestResult,
    pub results_per_test: HashMap<test::TestName, Option<MutationTestResult>>,
}

fn run_tests(
    tests: Vec<test_runner::Test>,
    external_tests_extra: Option<&ExternalTestsExtra>,
    mutant: Mutant,
    exhaustive: bool,
    isolated: bool,
    thread_pool: Option<ThreadPool>,
    test_concurrency: Option<usize>,
    eval_stream_writer: Option<EvaluationStreamWriter>,
    verbosity: u8,
) -> (HashMap<u32, MutationTestResults>, Vec<(test_runner::RunningTest, &'static MutationMeta)>) {
    let mutations = match mutant {
        Mutant::Mutation(mutant) => &[mutant.mutation],
        Mutant::Batch(mutant) => mutant.mutations,
    };

    let mut results = HashMap::<u32, MutationTestResults>::with_capacity(mutations.len());

    for &mutation in mutations {
        results.insert(mutation.id, MutationTestResults {
            result: MutationTestResult::Undetected,
            results_per_test: HashMap::with_capacity(metadata::reachable_tests_count(mutation, external_tests_extra)),
        });
    }

    let results = RefCell::new(results);
    let total_tests_count = tests.len();
    let mut completed_tests_count = 0;

    let mut on_test_event = |event, remaining_tests: &mut Vec<(test::TestId, test_runner::Test)>| -> Result<_, Infallible> {
        match event {
            test_runner::TestEvent::Wait(test_desc, thread_id) => {
                if let Some(eval_stream_writer) = &eval_stream_writer {
                    let mutation = match mutant {
                        Mutant::Mutation(mutant) => mutant.mutation,
                        Mutant::Batch(mutant) => {
                            mutant.mutations.iter().find(|mutation| is_reachable_test(mutation, &test_desc, external_tests_extra))
                                .expect("only tests which reach mutations should have been run: no mutation is reachable from this test")
                        }
                    };

                    eval_stream_writer.write_test_start(mutation, &test_desc, thread_id);
                }
            }
            test_runner::TestEvent::Result(test) => {
                completed_tests_count += 1;

                let mutation = match mutant {
                    Mutant::Mutation(mutant) => mutant.mutation,
                    Mutant::Batch(mutant) => {
                        mutant.mutations.iter().find(|mutation| is_reachable_test(mutation, &test.desc, external_tests_extra))
                            .expect("only tests which reach mutations should have been run: no mutation is reachable from this test")
                    }
                };

                if let Some(eval_stream_writer) = &eval_stream_writer {
                    eval_stream_writer.write_test_result(mutation, &test);
                }

                let mut results = results.borrow_mut();
                let mutation_results = results.get_mut(&mutation.id).expect("mutation result slot not allocated");

                match test.result {
                    | test_runner::TestResult::Ignored
                    | test_runner::TestResult::Ok => {
                        mutation_results.results_per_test.insert(test.desc.name.clone(), Some(MutationTestResult::Undetected));
                        return Ok(test_runner::Flow::Continue);
                    }

                    | test_runner::TestResult::Failed
                    | test_runner::TestResult::FailedMsg(_) => {
                        mutation_results.results_per_test.insert(test.desc.name.clone(), Some(MutationTestResult::Detected));
                        mutation_results.result = MutationTestResult::Detected;
                    }

                    test_runner::TestResult::CrashedMsg(_) => {
                        mutation_results.results_per_test.insert(test.desc.name.clone(), Some(MutationTestResult::Crashed));
                        // The tests after a crash still run: one that fails gives the mutation a detection verdict.
                        if mutation_results.result != MutationTestResult::Detected { mutation_results.result = MutationTestResult::Crashed; }
                        return Ok(test_runner::Flow::Continue);
                    }

                    test_runner::TestResult::TimedOut => {
                        mutation_results.results_per_test.insert(test.desc.name.clone(), Some(MutationTestResult::TimedOut));
                        // Only mark mutation with timed-out verdict if no other test has detected this mutation without timing out.
                        if mutation_results.result != MutationTestResult::Detected {
                            mutation_results.result = MutationTestResult::TimedOut;
                        }
                    }
                }

                // By default, tests for a mutation are only run until one of the tests detects the mutation, and
                // test evaluation is stopped early if all mutations are detected.
                if !exhaustive {
                    // Remove any remaining tests from the queue that are for the just detected mutation.
                    remaining_tests.retain(|(_, test)| !is_reachable_test(mutation, &test.desc, external_tests_extra));

                    // If all mutations have been detected, stop test evaluation early. One that crashed still has tests to run.
                    if results.iter().all(|(_, mutation_results)| matches!(mutation_results.result, MutationTestResult::Detected | MutationTestResult::TimedOut)) {
                        return Ok(test_runner::Flow::Stop);
                    }
                }
            }
            _ => {}
        }

        Ok(test_runner::Flow::Continue)
    };

    let [mutation, ..] = mutations else { return Default::default(); };
    let context = test_runner::progress::Context { phase: "evaluation", mutation_ids: &|desc| mutations.iter()
        .filter(|mutation| is_reachable_test(mutation, desc, external_tests_extra)).map(|mutation| mutation.id).collect() };

    let (in_process_tests, child_tests) = unrepeatable::split(tests, isolated);
    let Ok((_, lingering_tests)) = test_runner::run_tests_with_progress(in_process_tests, &mut on_test_event,
        test_runner::TestRunStrategy::InProcess(thread_pool), false, context, test_concurrency);
    let child_tests = unrepeatable::not_yet_detected(child_tests, &results.borrow(), exhaustive, mutations, external_tests_extra);
    let Ok((_, child_lingering_tests)) = test_runner::run_tests_with_progress(child_tests, &mut on_test_event,
        unrepeatable::in_child_processes(mutation.id), false, context, test_concurrency);

    let lingering_tests = lingering_tests.into_iter().chain(child_lingering_tests)
        .map(|test| {
            let mutation = match mutant {
                Mutant::Mutation(mutant) => mutant.mutation,
                Mutant::Batch(mutant) => {
                    mutant.mutations.iter().find(|mutation| is_reachable_test(mutation, &test.desc, external_tests_extra))
                        .expect("only tests which reach mutations should have been run: no mutation is reachable from this test")
                }
            };
            (test, mutation)
        })
        .collect::<Vec<_>>();

    let id = match mutant {
        Mutant::Mutation(mutant) => mutant.mutation.id,
        Mutant::Batch(mutant) => mutant.batch_id,
    };
    // One print for the line and the blank line after it, so mutants that run side by side never interleave them.
    println!("{id_opt}ran {completed} out of {total} {descr}{lingering_opt}\n",
        id_opt = if verbosity >= 1 { format!("{id}: ") } else { String::new() },
        completed = completed_tests_count,
        total = total_tests_count,
        descr = match total_tests_count {
            1 => "test",
            _ => "tests",
        },
        lingering_opt = match lingering_tests.is_empty() {
            false => format!(" ({} lingering)", lingering_tests.len()),
            true => "".to_owned(),
        },
    );

    (results.into_inner(), lingering_tests)
}

#[derive(Clone, Copy, Default)]
pub struct MutationOpStats {
    pub total_mutations_count: usize,
    pub undetected_mutations_count: usize,
    pub timed_out_mutations_count: usize,
    pub crashed_mutations_count: usize,
}

impl MutationOpStats {
    /// Excludes timeouts and crashes, which establish no detection verdict.
    pub fn detected_mutations_count(&self) -> usize {
        self.total_mutations_count
            - self.undetected_mutations_count
            - self.timed_out_mutations_count
            - self.crashed_mutations_count
    }

    /// The detected share of the mutations that reached a verdict, or `None` if none did.
    pub fn mutation_score(&self) -> Option<f64> {
        match self.total_mutations_count - self.timed_out_mutations_count - self.crashed_mutations_count {
            0 => None,
            resolved => Some(self.detected_mutations_count() as f64 / resolved as f64),
        }
    }
}

fn format_mutation_score(score: Option<f64>) -> String {
    score.map_or_else(|| "none".to_owned(), |score| format!("{:.2}%", score * 100_f64))
}

pub struct MutationAnalysisResults {
    pub total_mutations_count: usize,
    pub total_safe_mutations_count: usize,
    pub undetected_mutations_count: usize,
    pub undetected_safe_mutations_count: usize,
    pub timed_out_mutations_count: usize,
    pub timed_out_safe_mutations_count: usize,
    pub crashed_mutations_count: usize,
    pub crashed_safe_mutations_count: usize,
    pub mutation_detection_matrix: MutationDetectionMatrix,
    pub mutation_op_stats: HashMap<&'static str, MutationOpStats>,
    pub timeout_reruns: TimeoutReruns,
    pub duration: Duration,
}

impl MutationAnalysisResults {
    pub fn all_stats(&self) -> MutationOpStats {
        MutationOpStats {
            total_mutations_count: self.total_mutations_count,
            undetected_mutations_count: self.undetected_mutations_count,
            timed_out_mutations_count: self.timed_out_mutations_count,
            crashed_mutations_count: self.crashed_mutations_count,
        }
    }

    pub fn safe_stats(&self) -> MutationOpStats {
        MutationOpStats {
            total_mutations_count: self.total_safe_mutations_count,
            undetected_mutations_count: self.undetected_safe_mutations_count,
            timed_out_mutations_count: self.timed_out_safe_mutations_count,
            crashed_mutations_count: self.crashed_safe_mutations_count,
        }
    }

    pub fn unsafe_stats(&self) -> MutationOpStats {
        let (all, safe) = (self.all_stats(), self.safe_stats());
        MutationOpStats {
            total_mutations_count: all.total_mutations_count - safe.total_mutations_count,
            undetected_mutations_count: all.undetected_mutations_count - safe.undetected_mutations_count,
            timed_out_mutations_count: all.timed_out_mutations_count - safe.timed_out_mutations_count,
            crashed_mutations_count: all.crashed_mutations_count - safe.crashed_mutations_count,
        }
    }

    pub(crate) fn record_mutation_results(&mut self, mutation: &'static MutationMeta, mutation_result: MutationTestResults) {
        let op_stats = self.mutation_op_stats.entry(mutation.op_name).or_default();

        self.total_mutations_count += 1;
        op_stats.total_mutations_count += 1;
        if let MutationSafety::Safe = mutation.safety {
            self.total_safe_mutations_count += 1;
        }

        match mutation_result.result {
            MutationTestResult::Undetected => {
                self.undetected_mutations_count += 1;
                op_stats.undetected_mutations_count += 1;
                if let MutationSafety::Safe = mutation.safety {
                    self.undetected_safe_mutations_count += 1;
                }
            }

            MutationTestResult::Detected => {}
            MutationTestResult::TimedOut => {
                self.timed_out_mutations_count += 1;
                op_stats.timed_out_mutations_count += 1;
                if let MutationSafety::Safe = mutation.safety {
                    self.timed_out_safe_mutations_count += 1;
                }

            }
            MutationTestResult::Crashed => {
                self.crashed_mutations_count += 1;
                op_stats.crashed_mutations_count += 1;
                if let MutationSafety::Safe = mutation.safety {
                    self.crashed_safe_mutations_count += 1;
                }
            }
        }

        self.mutation_detection_matrix.insert(mutation.id, mutation_result.result, mutation_result.results_per_test.into_iter());
    }
}

fn journal_started(journal: Option<&WorkerJournal>, mutations: &[&'static MutationMeta]) {
    if let Some(journal) = journal {
        journal.started(&mutations.iter().map(|mutation| mutation.id).collect::<Vec<_>>());
    }
}

fn record_finished_mutation(results: &mut MutationAnalysisResults, journal: Option<&WorkerJournal>, mutation: &'static MutationMeta, mutation_result: MutationTestResults, timeout_rerun: bool) {
    if let Some(journal) = journal { journal.finished(mutation.id, &mutation_result, timeout_rerun); }
    if let MutationTestResult::Undetected = mutation_result.result {
        print!("{}", mutation.undetected_diagnostic);
    }
    results.record_mutation_results(mutation, mutation_result);
}

fn print_mutation(mutation: &MutationMeta, verbosity: u8) {
    print!("- ");
    if verbosity >= 1 {
        print!("{}: ", mutation.id);
    }
    println!("{unsafe_marker}[{op_name}] {display_name} at {display_location}",
        unsafe_marker = match mutation.safety {
            MutationSafety::Safe => "",
            MutationSafety::Tainted => "(tainted) ",
            MutationSafety::Unsafe => "(unsafe) ",
        },
        op_name = mutation.op_name,
        display_name = mutation.display_name,
        display_location = mutation.display_location,
    );
}

struct MutationAnalysis<'a, S: SubstMap + 'static> {
    opts: &'a Options,
    tests: &'a [test_runner::Test],
    external_tests_extra: Option<&'static ExternalTestsExtra>,
    meta_mutant: &'static MetaMutant<S>,
}

fn run_mutation_analysis<S: SubstMap + Sync>(
    analysis: &MutationAnalysis<'_, S>,
    thread_pool: Option<ThreadPool>,
    lingering_test_monitoring_thread: Arc<LingeringTestMonitoringThread>,
    eval_stream_writer: Option<EvaluationStreamWriter>,
    journal: Option<&WorkerJournal>,
) -> MutationAnalysisResults {
    let &MutationAnalysis { opts, tests, external_tests_extra, meta_mutant } = analysis;

    let mut results = MutationAnalysisResults {
        total_mutations_count: 0,
        total_safe_mutations_count: 0,
        undetected_mutations_count: 0,
        undetected_safe_mutations_count: 0,
        timed_out_mutations_count: 0,
        timed_out_safe_mutations_count: 0,
        crashed_mutations_count: 0,
        crashed_safe_mutations_count: 0,
        mutation_detection_matrix: MutationDetectionMatrix::new(meta_mutant.mutations.len()),
        mutation_op_stats: Default::default(),
        timeout_reruns: Default::default(),
        duration: Duration::ZERO,
    };

    journal::record_earlier_results(journal, &mut results, meta_mutant.mutations, tests);

    let t_start = Instant::now();
    let mut timed_out_mutations = vec![];

    match meta_mutant.mutation_parallelism {
        MutationParallelism::None(mutants) => {
            for mutant in mutants.iter().filter(|mutant| !journal::finished_before(journal, mutant.mutation)) {
                let mutation_result = evaluate_alone(analysis, (Mutant::Mutation(mutant), mutant.mutation), false, thread_pool.clone(), &lingering_test_monitoring_thread, eval_stream_writer.clone(), journal);
                timeouts::finish_mutation(&mut results, &mut timed_out_mutations, journal, analysis.tests, Mutant::Mutation(mutant), mutant.mutation, mutation_result);
            }
        }
        MutationParallelism::Batched(batched_mutants) => {
            for batched_mutant in batched_mutants.iter().filter(|batched_mutant| !batched_mutant.mutations.iter().all(|mutation| journal::finished_before(journal, mutation))) {
                // SAFETY: The test runs of the previous mutant have completed, so no other thread reads the handle; a lingering
                //         test is cancelled before it reads the handle again, as its thread is marked inactive.
                unsafe { meta_mutant.active_mutant_handle.replace(Some(S::with(batched_mutant.substitutions))); }

                if opts.verbosity >= 1 {
                    print!("{}: ", batched_mutant.batch_id);
                }
                match batched_mutant.mutations.len() {
                    1 => println!("applying batch of 1 mutation:"),
                    n => println!("applying batch of {n} mutations:"),
                }
                for mutation in batched_mutant.mutations {
                    print_mutation(mutation, opts.verbosity);
                }
                println!();

                let mut tests = clone_tests(tests.iter().filter(|test| batched_mutant.mutations.iter().any(|mutation| is_reachable_test(mutation, &test.desc, external_tests_extra))));
                order_tests(opts, &mut tests, external_tests_extra, batched_mutant.mutations);
                maximize_mutation_parallelism(&mut tests, external_tests_extra, batched_mutant.mutations);

                journal_started(journal, batched_mutant.mutations);
                let (mut run_results, lingering_tests) = run_tests(tests, external_tests_extra, Mutant::Batch(batched_mutant), opts.exhaustive, journal::isolates(journal, opts.mutation_isolation, batched_mutant.mutations), thread_pool.clone(), None, eval_stream_writer.clone(), opts.verbosity);
                lingering_test_monitoring_thread.submit_lingering_tests(lingering_tests);

                for mutation in batched_mutant.mutations.iter().filter(|mutation| !journal::finished_before(journal, mutation)) {
                    let Some(mutation_result) = run_results.remove(&mutation.id) else { unreachable!() };
                    timeouts::finish_mutation(&mut results, &mut timed_out_mutations, journal, analysis.tests, Mutant::Batch(batched_mutant), mutation, mutation_result);
                }
            }
        }
        MutationParallelism::DynamicallyScheduled(mutants, mutation_conflicts) => {
            let Some(thread_pool) = &thread_pool else {
                println!("dynamic, parallel scheduling of mutations requires a thread pool: rerun with `--use-thread-pool`");
                process::exit(exit_code::USAGE);
            };
            let max_thread_count = thread_pool.max_thread_count();

            let mut remaining_mutants = mutants.iter().filter(|mutant| !journal::finished_before(journal, mutant.mutation))
                .map(|mutant| ScheduledMutant::new(mutant, journal, opts.mutation_isolation)).collect::<Vec<_>>();

            struct RunningMutant {
                scheduled: ScheduledMutant,
                join_handle: thread::JoinHandle<MutationTestResults>,
            }

            let mut running_mutants = HashMap::<u32, RunningMutant>::with_capacity(max_thread_count);

            let mut newly_scheduled_mutants = Vec::<ScheduledMutant>::with_capacity(max_thread_count);
            while !running_mutants.is_empty() || !remaining_mutants.is_empty() {
                // A running mutant holds a slot even while its tests run in child processes, outside the pool.
                let active_thread_count = thread_pool.active_count().max(running_mutants.len());

                while active_thread_count + newly_scheduled_mutants.len() < max_thread_count && !remaining_mutants.is_empty() {
                    let Some(mutant) = remaining_mutants.extract_if(.., |candidate| {
                        let scheduled = newly_scheduled_mutants.iter().copied().chain(running_mutants.values().map(|running| running.scheduled));
                        scheduling::runs_alongside(*candidate, scheduled, mutation_conflicts)
                    }) .next() else { break; };

                    newly_scheduled_mutants.push(mutant);
                }

                let scheduled = !newly_scheduled_mutants.is_empty();
                if scheduled {
                    // Activate substitutions for running mutants, and the mutants we are about to schedule.
                    let scheduled = running_mutants.values().map(|running| running.scheduled).chain(newly_scheduled_mutants.iter().copied());
                    unsafe { meta_mutant.active_mutant_handle.replace(Some(scheduling::in_process_substitutions(scheduled))); }

                    for scheduled_mutant in newly_scheduled_mutants.drain(..) {
                        let mutant = scheduled_mutant.mutant;
                        println!("applying mutation:");
                        print_mutation(mutant.mutation, opts.verbosity);
                        println!();

                        let mut tests = clone_tests(tests.iter().filter(|test| is_reachable_test(mutant.mutation, &test.desc, external_tests_extra)));
                        order_tests(opts, &mut tests, external_tests_extra, &[mutant.mutation]);

                        let job_exhaustive = opts.exhaustive;
                        let job_isolated = scheduled_mutant.isolated;
                        let job_thread_pool = Some(thread_pool.clone());
                        let job_eval_stream_writer = eval_stream_writer.clone();
                        let job_lingering_test_monitoring_thread = lingering_test_monitoring_thread.clone();
                        let job_verbosity = opts.verbosity;
                        let job = move || {
                            // Mutants running side by side share the pool's slots, so each runs one test at a time.
                            let (mut run_results, lingering_tests) = run_tests(tests, external_tests_extra, Mutant::Mutation(mutant), job_exhaustive, job_isolated, job_thread_pool, Some(1), job_eval_stream_writer, job_verbosity);
                            job_lingering_test_monitoring_thread.submit_lingering_tests(lingering_tests);

                            let Some(result) = run_results.remove(&mutant.mutation.id) else { unreachable!() };
                            result
                        };

                        journal_started(journal, &[mutant.mutation]);
                        let thread = thread::Builder::new().name(format!("mutation {}", mutant.mutation.id));
                        let handle = match thread.spawn(job) {
                            Ok(handle) => handle,
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => panic!("reached thread limit"),
                            Err(e) => panic!("failed to spawn control thread for mutation harness: {e}"),
                        };

                        running_mutants.insert(mutant.mutation.id, RunningMutant { scheduled: scheduled_mutant, join_handle: handle });
                    }
                }

                let mut any_removed = false;
                for (_, completed_mutant) in running_mutants.extract_if(|_, running_mutant| running_mutant.join_handle.is_finished()) {
                    any_removed = true;

                    let mutant = completed_mutant.scheduled.mutant;

                    let Ok(mutation_result) = completed_mutant.join_handle.join() else { unreachable!() };
                    timeouts::finish_mutation(&mut results, &mut timed_out_mutations, journal, analysis.tests, Mutant::Mutation(mutant), mutant.mutation, mutation_result);
                }

                if any_removed {
                    // Remove active substitutions for just-completed mutations by
                    // activating substitutions only for the remaining running mutations.
                    let scheduled = running_mutants.values().map(|running| running.scheduled);
                    unsafe { meta_mutant.active_mutant_handle.replace(Some(scheduling::in_process_substitutions(scheduled))); }
                } else if !scheduled {
                    // Nothing started or finished: wait rather than spin a core the tests could use.
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    timeouts::confirm_timeouts(analysis, timed_out_mutations, &mut results, thread_pool, &lingering_test_monitoring_thread, eval_stream_writer, journal);

    results.duration = t_start.elapsed();

    results
}

/// Evaluates `mutation` while no other mutant runs; a timeout rerun runs one test at a time, with longer limits.
fn evaluate_alone<S: SubstMap + Sync>(analysis: &MutationAnalysis<'_, S>, (mutant, mutation): (Mutant, &'static MutationMeta), timeout_rerun: bool, thread_pool: Option<ThreadPool>, lingering_test_monitoring_thread: &LingeringTestMonitoringThread, eval_stream_writer: Option<EvaluationStreamWriter>, journal: Option<&WorkerJournal>) -> MutationTestResults {
    let &MutationAnalysis { opts, external_tests_extra, meta_mutant, .. } = analysis;

    // SAFETY: The earlier test runs have ended, so no thread reads the handle: a test still running is marked
    //         abandoned before the run ends, and an abandoned test reads no substitution.
    unsafe { meta_mutant.active_mutant_handle.replace(Some(S::with(mutant.substitutions()))); }

    let tests = alone::tests(analysis, mutation, timeout_rerun);
    if !timeout_rerun { journal_started(journal, &[mutation]); }
    let (mut run_results, lingering_tests) = run_tests(tests, external_tests_extra, mutant, opts.exhaustive, journal::isolates(journal, opts.mutation_isolation, &[mutation]), thread_pool, timeout_rerun.then_some(1), eval_stream_writer, opts.verbosity);
    lingering_test_monitoring_thread.submit_lingering_tests(lingering_tests);

    let Some(mutation_result) = run_results.remove(&mutation.id) else { unreachable!() };
    mutation_result
}

fn print_mutation_analysis_epilogue(results: &MutationAnalysisResults, verbosity: u8) {
    if verbosity >= 1 {
        let mut op_names = results.mutation_op_stats.keys().collect::<Vec<_>>();
        op_names.sort_unstable();

        let op_name_w = op_names.iter().map(|s| s.len()).max().unwrap_or(0);
        let detected_w = results.mutation_op_stats.values().map(|s| s.detected_mutations_count().checked_ilog10().unwrap_or(0) as usize + 1).max().unwrap_or(0);
        let timed_out_w = results.mutation_op_stats.values().map(|s| s.timed_out_mutations_count.checked_ilog10().unwrap_or(0) as usize + 1).max().unwrap_or(0);
        let crashed_w = results.mutation_op_stats.values().map(|s| s.crashed_mutations_count.checked_ilog10().unwrap_or(0) as usize + 1).max().unwrap_or(0);
        let undetected_w = results.mutation_op_stats.values().map(|s| s.undetected_mutations_count.checked_ilog10().unwrap_or(0) as usize + 1).max().unwrap_or(0);

        for op_name in op_names {
            let op_stats = results.mutation_op_stats.get(op_name).map(|s| *s).unwrap_or_default();

            println!("{op_name:>op_name_w$}: {score:>7}. {detected:>detected_w$} detected ({timed_out:>timed_out_w$} timed out; {crashed:>crashed_w$} crashed); {undetected:>undetected_w$} undetected",
                score = format_mutation_score(op_stats.mutation_score()),
                detected = op_stats.detected_mutations_count(),
                timed_out = op_stats.timed_out_mutations_count,
                crashed = op_stats.crashed_mutations_count,
                undetected = op_stats.undetected_mutations_count,
            );
        }

        println!();
    }

    for (label, stats) in [("mutations", results.all_stats()), ("safe", results.safe_stats()), ("unsafe", results.unsafe_stats())] {
        println!("{label:>9}: {score}. {detected} detected ({timed_out} timed out; {crashed} crashed); {undetected} undetected; {total} total",
            score = format_mutation_score(stats.mutation_score()),
            detected = stats.detected_mutations_count(),
            timed_out = stats.timed_out_mutations_count,
            crashed = stats.crashed_mutations_count,
            undetected = stats.undetected_mutations_count,
            total = stats.total_mutations_count,
        );
    }

    results.timeout_reruns.print();
    summary::record_evaluation(results);
}

pub fn mutest_main(args: &[&str], tests: Vec<test::TestDescAndFn>, external_tests_extra: Option<&'static ExternalTestsExtra>, meta_mutant: &'static MetaMutant<impl SubstMap + Sync>) {
    let mode = match () {
        _ if let Some(flakes_arg) = args.iter().flat_map(|arg| arg.strip_prefix("--flakes=")).next() => {
            let Some(iterations_count) = flakes_arg.parse::<usize>().ok() else {
                println!("invalid flakiness iterations count `{flakes_arg}`: expected a whole number");
                process::exit(exit_code::USAGE);
            };
            config::Mode::Flakes { iterations_count }
        }

        _ => config::Mode::Evaluate,
    };

    let harness = summary::Harness::new(meta_mutant.cargo_package_name, meta_mutant.cargo_target_kind, meta_mutant.crate_name, external_tests_extra.map(|extra| extra.test_crate_name));
    let opts = Options {
        mode,
        verbosity: args.iter().filter(|&arg| *arg == "-v").count() as u8,
        report_timings: args.contains(&"--timings"),
        print_opts: config::PrintOptions {
            detection_matrix: args.contains(&"--print=detection-matrix").then_some(()),
            subsumption_matrix: args.contains(&"--print=subsumption-matrix").then_some(()),
        },
        write_opts: args.iter().flat_map(|arg| arg.strip_prefix("--metadata-out-root-dir=")).next().map(|out_dir_str| config::WriteOptions {
            out_dir: harness.metadata_dir_under(Path::new(out_dir_str)),
            eval_stream: args.contains(&"--Zwrite-json-eval-stream").then_some(()),
        }),
        exhaustive: args.contains(&"--exhaustive"),
        test_timeout: config::TestTimeout::Auto,
        test_ordering: config::TestOrdering::ExecTime,
        mutation_isolation: match args.iter().flat_map(|arg| arg.strip_prefix("--isolate=")).next() {
            None | Some("unsafe") => config::MutationIsolation::Unsafe,
            Some("all") => config::MutationIsolation::All,
            Some(arg) => {
                println!("invalid isolation mode `{arg}`: expected `unsafe` or `all`");
                process::exit(exit_code::USAGE);
            }
        },
        use_thread_pool: args.contains(&"--use-thread-pool"),
    };
    summary::start(harness);

    let t_start = supervisor::run_start();
    let mut write_duration = Duration::ZERO;

    let eval_stream_writer = match &opts.write_opts {
        Some(write_opts) if let Some(()) = write_opts.eval_stream => {
            Some(EvaluationStreamWriter::new(&write_opts.out_dir.join("evaluation.jsonl"), t_start, journal::worker().is_some_and(WorkerJournal::resumes)))
        }
        _ => None,
    };

    let t_test_profiling_start = Instant::now();
    let mut profiled_tests = profiling::reference_run(tests, journal::worker(), opts.mutation_isolation, meta_mutant.loops);
    let test_profiling_duration = t_test_profiling_start.elapsed();

    sort_profiled_tests_by_exec_time(&mut profiled_tests);

    let mut unmutated_test_exec_times = HashMap::<test::TestName, Duration>::with_capacity(profiled_tests.len());
    for profiled_test in &profiled_tests {
        match profiled_test.exec_time {
            Some(exec_time) => {
                unmutated_test_exec_times.insert(profiled_test.test.desc.name.clone(), exec_time);
                if opts.report_timings {
                    println!("{} took {:?}", profiled_test.test.desc.name.as_slice(), exec_time);
                }
            }
            None => println!("{} was not profiled", profiled_test.test.desc.name.as_slice()),
        }
    }
    println!();

    let tests = profiled_tests.into_iter()
        .filter(|profiled_test| !matches!(profiled_test.result, test_runner::TestResult::Ignored))
        .map(|profiled_test| {
            let test::TestDescAndFn { desc, testfn: test_fn } = profiled_test.test;

            let auto_test_timeout = profiled_test.exec_time.map(profiling::auto_test_timeout);

            let timeout = match opts.test_timeout {
                config::TestTimeout::None => None,
                config::TestTimeout::Auto => Some(auto_test_timeout.expect("no test timeout could be deduced automatically")),
                config::TestTimeout::Explicit(test_timeout) => {
                    if let Some(auto_test_timeout) = auto_test_timeout {
                        if test_timeout < auto_test_timeout {
                            println!("warning: explicit test timeout is less than the recommended test timeout based on the profiled reference run\n");
                        }
                    }

                    Some(test_timeout)
                }
            };

            test_runner::Test { desc, test_fn, timeout, unrepeatable: profiled_test.unrepeatable }
        })
        .collect::<Vec<_>>();

    let thread_pool = opts.use_thread_pool.then(|| {
        let concurrency = test_runner::concurrency();
        ThreadPool::new(concurrency, Some("test_thread_pool".to_owned()), None)
    });
    if let Some(thread_pool) = &thread_pool {
        println!("using thread pool of size {} for running tests", thread_pool.max_thread_count());
        println!();
    }

    let monitoring_thread_eval_stream_writer = eval_stream_writer.clone();
    let lingering_test_monitoring_thread = Arc::new(LingeringTestMonitoringThread::set_up(move |event| {
        match event {
            LingeringTestEvent::Completion(completed_test, mutation) => {
                if let Some(eval_stream_writer) = &monitoring_thread_eval_stream_writer {
                    eval_stream_writer.write_test_result(mutation, &completed_test);
                }
            }
            LingeringTestEvent::Termination(running_test, mutation) => {
                if let Some(eval_stream_writer) = &monitoring_thread_eval_stream_writer {
                    let exec_time = running_test.start_time.elapsed();
                    let completed_test = test_runner::CompletedTest {
                        id: test::TestId(0),
                        desc: running_test.desc.clone(),
                        result: test_runner::TestResult::TimedOut,
                        exec_time: Some(exec_time),
                        stdout: vec![],
                    };
                    eval_stream_writer.write_test_result(mutation, &completed_test);
                }
            }
        }
    }));

    let analysis = MutationAnalysis { opts: &opts, tests: &tests, external_tests_extra, meta_mutant };

    match opts.mode {
        config::Mode::Evaluate => {
            let results = run_mutation_analysis(&analysis, thread_pool, lingering_test_monitoring_thread.clone(), eval_stream_writer, journal::worker());
            #[cfg(all(test, target_os = "linux"))]
            regression_fixture::after_mutations();

            if let Some(write_opts) = &opts.write_opts {
                let t_write_start = Instant::now();
                write_evaluation(write_opts, &tests, &unmutated_test_exec_times, iter::once(&results), None, test_profiling_duration, t_start.elapsed());
                write_duration += t_write_start.elapsed();
            }

            if let Some(()) = &opts.print_opts.detection_matrix {
                print_mutation_detection_matrix(&results.mutation_detection_matrix, &tests, !opts.exhaustive);
            }

            if let Some(()) = &opts.print_opts.subsumption_matrix {
                let mutation_subsumption_matrix = MutationSubsumptionMatrix::build(&results.mutation_detection_matrix, &tests);
                print_mutation_subsumption_matrix(&mutation_subsumption_matrix, meta_mutant.mutations, !opts.exhaustive);
            }

            LingeringTestMonitoringThread::finish(lingering_test_monitoring_thread);

            print_mutation_analysis_epilogue(&results, opts.verbosity);

            if opts.report_timings {
                println!("\nfinished in {total:.2?} (profiling {profiling:.2?}; tests {tests:.2?}; write {write:.2?}{earlier})",
                    total = t_start.elapsed(),
                    profiling = test_profiling_duration,
                    tests = results.duration,
                    write = write_duration, earlier = supervisor::earlier_workers_timing(),
                );
            }

            crate::completion::finish(verdict_exit_code(&results));
        }

        config::Mode::Flakes { iterations_count } => {
            let t_flaky_iterations_start = Instant::now();

            let mut results = Vec::with_capacity(iterations_count);

            for iteration in 1..=iterations_count {
                println!("running iteration {iteration} out of {iterations_count}");
                println!();

                // The journal names each mutation once, and every iteration runs them all again.
                let iteration_results = run_mutation_analysis(&analysis, thread_pool.clone(), lingering_test_monitoring_thread.clone(), eval_stream_writer.clone(), None);

                if let Some(()) = &opts.print_opts.detection_matrix {
                    print_mutation_detection_matrix(&iteration_results.mutation_detection_matrix, &tests, !opts.exhaustive);
                }

                if let Some(()) = &opts.print_opts.subsumption_matrix {
                    let mutation_subsumption_matrix = MutationSubsumptionMatrix::build(&iteration_results.mutation_detection_matrix, &tests);
                    print_mutation_subsumption_matrix(&mutation_subsumption_matrix, meta_mutant.mutations, !opts.exhaustive);
                }

                print_mutation_analysis_epilogue(&iteration_results, opts.verbosity);

                if opts.report_timings {
                    println!("\nfinished in {tests:.2?}",
                        tests = iteration_results.duration,
                    );
                }

                println!();

                results.push(iteration_results);
            }

            LingeringTestMonitoringThread::finish(lingering_test_monitoring_thread);

            if let Some(write_opts) = &opts.write_opts {
                let t_write_start = Instant::now();
                write_evaluation(write_opts, &tests, &unmutated_test_exec_times, &results, None, test_profiling_duration, t_start.elapsed());
                write_duration += t_write_start.elapsed();
            }

            let total_mutations_count = meta_mutant.mutations.len();
            let mutation_detection_matrices = results.iter().map(|run_results| &run_results.mutation_detection_matrix).collect::<Vec<_>>();
            let mutation_flakiness_matrix = MutationFlakinessMatrix::build(total_mutations_count, &mutation_detection_matrices);

            print_mutation_flakiness_matrix(&mutation_flakiness_matrix, &tests);

            print_mutation_flakiness_epilogue(&mutation_flakiness_matrix, &tests);

            println!("\nfinished in {total:.2?} (profiling {profiling:.2?}; iterations {iterations:.2?}; write {write:.2?})",
                total = t_start.elapsed(),
                profiling = test_profiling_duration,
                iterations = t_flaky_iterations_start.elapsed(),
                write = write_duration,
            );
            crate::completion::finish(exit_code::SUCCESS);
        }
    }
}

fn verdict_exit_code(results: &MutationAnalysisResults) -> i32 {
    exit_code::worst([
        (results.undetected_mutations_count > 0).then_some(exit_code::MISSED),
        (results.timed_out_mutations_count > 0).then_some(exit_code::TIMED_OUT),
    ].into_iter().flatten())
}

const MUTEST_ISOLATED_WORKER_MUTATION_ID: &str = protocol_var!("__MUTEST_ISOLATED_WORKER_MUTATION_ID");

fn mutest_isolated_worker(tests: Vec<test::TestDescAndFn>, report: Option<std::fs::File>, meta_mutant: &'static MetaMutant<impl SubstMap>) -> ! {
    let mutation_id = env::var(MUTEST_ISOLATED_WORKER_MUTATION_ID).unwrap()
        .parse::<u32>().expect(&format!("{MUTEST_ISOLATED_WORKER_MUTATION_ID} must be a number"));

    let Some(mutant) = meta_mutant.find_mutant_with_mutation(mutation_id) else { panic!("{MUTEST_ISOLATED_WORKER_MUTATION_ID} must be a valid id") };

    // SAFETY: No other thread is running yet, no one else is reading from the handle yet.
    unsafe { meta_mutant.active_mutant_handle.replace(Some(SubstMap::with(mutant.substitutions()))); }

    test_runner::run_tests_in_spawned_subprocess(tests, report);
}

fn mutest_simulate_main<S: SubstMap>(args: &[&str], tests: Vec<test::TestDescAndFn>, mutant: &'static StandaloneMutantMeta, active_mutant_handle: &'static ActiveMutantHandle<S>) {
    let _verbosity = args.iter().filter(|&arg| *arg == "-v").count() as u8;
    let report_timings = args.contains(&"--timings");
    let use_thread_pool = args.contains(&"--use-thread-pool");

    let t_start = Instant::now();

    let thread_pool = use_thread_pool.then(|| {
        let concurrency = test_runner::concurrency();
        ThreadPool::new(concurrency, Some("test_thread_pool".to_owned()), None)
    });

    print!("running {} tests", tests.len());
    if let Some(thread_pool) = &thread_pool {
        print!(" using thread pool of size {}", thread_pool.max_thread_count());
    }
    println!();

    let total_tests_count = tests.len();
    let mut failed_tests_count = 0;
    let mut ignored_tests_count = 0;
    let mut crashed_tests_count = 0;

    // SAFETY: No other thread is running yet, no one else is reading from the handle yet.
    unsafe { active_mutant_handle.replace(Some(S::with(mutant.substitutions))); }

    let tests_to_run = runnable_tests(&tests);

    let on_test_event = |event, _remaining_tests: &mut Vec<(test::TestId, test_runner::Test)>| -> Result<_, Infallible> {
        match event {
            test_runner::TestEvent::Result(test) => {
                match test.result {
                    test_runner::TestResult::Ignored => {
                        println!("test {} ... \x1b[1;33mignored\x1b[0m", test.desc.name.as_slice());
                        ignored_tests_count += 1;
                    }

                    test_runner::TestResult::Ok => {
                        println!("test {} ... \x1b[1;32mok\x1b[0m", test.desc.name.as_slice());
                    }

                    | test_runner::TestResult::Failed
                    | test_runner::TestResult::FailedMsg(_) => {
                        println!("test {} ... \x1b[1;31mFAILED\x1b[0m", test.desc.name.as_slice());
                        failed_tests_count += 1;
                    }
                    test_runner::TestResult::CrashedMsg(_) => {
                        println!("test {} ... crashed (incomplete)", test.desc.name.as_slice());
                        crashed_tests_count += 1;
                    }

                    test_runner::TestResult::TimedOut => unreachable!(),
                }
            }
            _ => {}
        }

        Ok(test_runner::Flow::Continue)
    };

    let test_run_strategy = match mutant.mutation.is_unsafe() {
        false => test_runner::TestRunStrategy::InProcess(thread_pool),
        true => test_runner::TestRunStrategy::InIsolatedChildProcess({
            let mutation_id = mutant.mutation.id;
            Arc::new(move |cmd| {
                cmd.env(MUTEST_ISOLATED_WORKER_MUTATION_ID, mutation_id.to_string());
                #[cfg(all(test, target_os = "linux"))]
                regression_fixture::run_fixture_entry_only(cmd);
            })
        }),
    };

    let Ok(_) = test_runner::run_tests_with_progress(tests_to_run, on_test_event, test_run_strategy, false,
        test_runner::progress::Context { phase: "simulation", mutation_ids: &|_| vec![mutant.mutation.id] }, None);
    if crashed_tests_count > 0 {
        eprintln!("simulation incomplete: {crashed_tests_count} isolated tests crashed");
        process::exit(exit_code::PANIC);
    }

    println!("test result: {result}. {passed} passed; {failed} failed; {ignored} ignored",
        result = match failed_tests_count {
            0 => "\x1b[1;32mok\x1b[0m",
            _ => "\x1b[1;31mFAILED\x1b[0m",
        },
        passed = total_tests_count - failed_tests_count,
        failed = failed_tests_count,
        ignored = ignored_tests_count,
    );

    if report_timings {
        println!("\nfinished in {total:.2?}",
            total = t_start.elapsed(),
        );
    }

    crate::completion::finish(if failed_tests_count == 0 { exit_code::MISSED } else { exit_code::SUCCESS });
}

/// Set by the supervisor to its worker's executable, so that this binary run again by a test runs as libtest.
pub(crate) const RUN_AS_LIBTEST_VAR: &str = protocol_var!("__MUTEST_RUN_AS_LIBTEST");

fn runs_as_libtest() -> bool {
    let Some(marked_exe) = env::var_os(RUN_AS_LIBTEST_VAR) else { return false; };
    env::current_exe().is_ok_and(|exe| exe.as_os_str() == marked_exe)
}

pub fn mutest_main_static(test_suite: TestSuite<'_>, meta_mutant: &'static MetaMutant<impl SubstMap + Sync>) {
    test_runner::inherit_test_thread_state(); test_runner::dispatch_subprocess_owner();
    let TestSuite::Tests(tests, external_tests_extra) = test_suite;
    let (test_name, runner_pid, list) = (env::var(test_runner::TEST_SUBPROCESS_INVOCATION), env::var_os(test_runner::TEST_RUNNER_PID_VAR), env::var_os(test_runner::TESTS_OF_CHILD_VAR));
    // SAFETY: No other thread is running.
    unsafe { env::remove_var(test_runner::TEST_SUBPROCESS_INVOCATION); env::remove_var(test_runner::TEST_RUNNER_PID_VAR); env::remove_var(test_runner::TESTS_OF_CHILD_VAR); }
    if let Ok(test_name) = test_name {
        crate::supervisor::end_with_runner(runner_pid);
        let (tests, report, loops) = test_runner::tests_of_child(tests, &test_name, list);
        loops.filter(|loops| !loops.is_empty()).inspect(|loops| crate::loop_limit::limit_loops(meta_mutant.loops, Some(loops)));
        mutest_isolated_worker(tests.into_iter().map(make_owned_test_def).collect(), report, meta_mutant)
    }

    let args = env::args().collect::<Vec<_>>();
    let args = args.iter().map(String::as_ref).collect::<Vec<&str>>();

    // NOTE: A worker's own environment marks this binary to run as libtest, for the tests the worker starts.
    let handoff = if cfg!(any(unix, windows)) { supervisor::take_worker_handoff() } else { Some(Default::default()) };
    if handoff.is_none() && runs_as_libtest() {
        let exit_code = test::test_main(&env::args().collect::<Vec<_>>(), tests);
        process::exit(if exit_code == process::ExitCode::SUCCESS { 0 } else { ERROR_EXIT_CODE });
    }
    let Some(handoff) = handoff else { supervisor::supervise() };

    test_runner::progress::initialize(handoff.progress_directory, handoff.progress_nonce);
    test_runner::progress::require(args.contains(&"--require-progress"));
    journal::open_for_worker(handoff.journal);

    let owned_tests = tests.iter().map(|test| make_owned_test_def(test)).collect::<Vec<_>>();

    if let Some(mutation_id_str) = args.iter().flat_map(|arg| arg.strip_prefix("--simulate=")).next() {
        let Some(mutation_id) = mutation_id_str.parse::<u32>().ok() else {
            println!("invalid mutation id `{mutation_id_str}`");
            process::exit(exit_code::USAGE);
        };
        let Some(mutant) = meta_mutant.find_mutant_with_mutation(mutation_id) else {
            println!("cannot find mutation with id {mutation_id}");
            process::exit(exit_code::USAGE);
        };
        let Mutant::Mutation(mutant) = mutant else {
            println!("cannot simulate individual mutations: mutations are baked into batches, disable mutation batching");
            process::exit(exit_code::USAGE);
        };

        return mutest_simulate_main(&args, owned_tests, mutant, meta_mutant.active_mutant_handle);
    }

    mutest_main(&args, owned_tests, external_tests_extra, meta_mutant)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod regression_fixture;
