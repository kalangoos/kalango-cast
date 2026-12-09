//! The one thread GTK runs on in the tests (it is initialized once per process, on one thread): every page test hands
//! its work to it, one at a time.

pub(crate) use crate::on_gtk;
