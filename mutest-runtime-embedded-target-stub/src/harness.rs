use core::cell::Cell;
use core::fmt::{self, Debug};

use crate::metadata::{MetaMutant, SubstLocIdx, SubstMap, SubstMeta, TestSuite};

/// The active substitution map of a meta-mutant program, which keeps the handle in a `static`, or other pinned memory.
/// A read stays valid while another thread swaps the map: it returns the substitution metadata of the old map or the new one.
pub struct ActiveMutantHandle<S: SubstMap>(Cell<Option<S>>);

impl<S: SubstMap> ActiveMutantHandle<S> {
    pub const fn empty() -> Self {
        Self(Cell::new(None))
    }

    pub const fn with(v: S) -> Self {
        Self(Cell::new(Some(v)))
    }

    #[inline]
    pub fn subst_at(self: &'static Self, subst_loc_idx: SubstLocIdx) -> Option<SubstMeta> {
        // SAFETY: We are acquiring a reference to the static memory location backing the handle
        //         and the value is allowed to change before the substitution metadata is read.
        let subst_map_ref = (unsafe { &*self.0.as_ptr() }).as_ref();

        subst_map_ref.and_then(|subst| subst.subst_at(subst_loc_idx))
    }

    /// # Safety
    /// The substitution location index must be valid for the active substitution map.
    #[inline]
    pub unsafe fn subst_at_unchecked(self: &'static Self, subst_loc_idx: SubstLocIdx) -> Option<SubstMeta> {
        // SAFETY: We are acquiring a reference to the static memory location backing the handle
        //         and the value is allowed to change before the substitution metadata is read.
        let subst_map_ref = (unsafe { &*self.0.as_ptr() }).as_ref();

        // SAFETY: The caller must ensure that the substitution location index is
        //         valid for the active substitution map.
        subst_map_ref.and_then(|subst| unsafe { subst.subst_at_unchecked(subst_loc_idx) })
    }

    #[inline]
    pub fn runs_mutation_at(&'static self, _entered: SubstMeta, subst_loc_idx: SubstLocIdx, mutation_id: u32) -> bool {
        self.subst_at(subst_loc_idx).is_some_and(|subst| subst.mutation.id == mutation_id)
    }
}

// SAFETY: While access to the handle data is not synchronized, nothing mutates the handle after its construction.
unsafe impl<S: SubstMap> Sync for ActiveMutantHandle<S> {}

impl<S: SubstMap> Debug for ActiveMutantHandle<S> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_tuple("ActiveMutantHandle")
            .field(&format_args!("_"))
            .finish()
    }
}

pub fn mutest_main_static(_test_suite: TestSuite<'_>, _meta_mutant: &'static MetaMutant<impl SubstMap>) {
    todo!("mutest_runtime_embedded_target_stub::mutest_main_static");
}
