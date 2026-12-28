/// Work already charged towards a transition that can yield before it commits.
#[derive(Clone, Copy, Debug, Default)]
#[repr(transparent)]
pub(crate) struct WorkCredit<T>(pub(crate) T);

impl<T: Default> WorkCredit<T> {
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.0 = T::default();
    }
}
