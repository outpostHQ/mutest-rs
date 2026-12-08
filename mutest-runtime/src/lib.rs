#![feature(deadline_api)]
#![feature(decl_macro)]
#![feature(iter_array_chunks)]
#![feature(thread_id_value)]
#![feature(thread_spawn_hook)]

#![feature(test)]
#![feature(internal_output_capture)]

extern crate test;

// `static_map!` reaches phf through a `$crate` re-export; inside this crate it keeps its usual name.
extern crate __mutest_runtime_public_dep_phf as phf;

/// The name of a variable of the process protocol. Under mutation, the crate gives its variables other names,
/// so that the harness that runs its tests does not take the variables of the crate's own test children as its own.
macro_rules! protocol_var {
    ($name:literal) => { if cfg!(mutest) { concat!($name, "_UNDER_MUTATION") } else { $name } };
}

pub mod test_runner;
pub mod thread_pool;

pub mod data_structures;

pub mod detections;
pub mod flakiness;
pub mod subsumption;

pub mod write;

mod config;
pub use config::*;

mod harness;
pub use harness::*;

mod metadata;
pub use metadata::*;

// NOTE: Codegen in mutest-emit prints blocks from pre-2024 macro expansions through this macro.
pub use mutest_edition_2021::block as edition_2021_block;

mod journal;
mod json;
mod completion;
mod summary;
mod supervisor;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use supervisor::{adopt_orphans, children};

pub use test_runner::is_test_thread_active;
mod loop_limit;
pub use loop_limit::{LoopRecord, loop_goes_on};

#[doc(hidden)]
pub const PROGRESS_PROTOCOL_VERSION: u32 = 1;
