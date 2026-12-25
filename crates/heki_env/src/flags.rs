//! The value a key takes when a table leaves it out, for the keys whose check reads an unset
//! value as one of two. The key's schema `default` and the check's reading of an unset key both
//! take it from here, so they cannot differ, and a contract kind that needed another value would
//! get its own constant here.

/// `subclasses` of `call-owners`: a class target also names the subclasses.
pub const SUBCLASSES: bool = true;

/// `relax-async-in-tests`: the async rules leave test code alone.
pub const RELAX_ASYNC_IN_TESTS: bool = true;

/// `relax-slowdown-in-tests`: the rules that report slower code leave test code alone.
pub const RELAX_SLOWDOWN_IN_TESTS: bool = true;
