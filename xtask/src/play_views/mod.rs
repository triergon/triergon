//! Inputs and reference pins for the play views worker.

mod seek;

pub(crate) fn seek(root: &std::path::Path, args: &[String]) -> Result<(), String> {
    seek::main(root, args)
}
