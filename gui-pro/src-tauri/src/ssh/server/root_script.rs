//! The frame of a root script and how its answer is read.
//!
//! A script answers with lines: a bare token or `KEY=value`. [`wrap`] prints [`END_TOKEN`] last,
//! so an answer that a broken session cut off is never taken for a whole one.

/// Last line of every script.
pub(crate) const END_TOKEN: &str = "TT_SCRIPT_END";

/// One root shell for one script: the body is read whole before it starts, sees no input, and
/// may end itself early without the end token getting lost.
pub(crate) fn wrap(script: &str) -> String {
    format!("{{\n(\n{script}\n)\necho {END_TOKEN}\n}} </dev/null")
}

pub(crate) fn is_complete(out: &str) -> bool {
    out.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.trim() == END_TOKEN)
}

pub(crate) fn value<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    out.lines()
        .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
        .map(str::trim)
}

pub(crate) fn has(out: &str, token: &str) -> bool {
    out.lines().any(|line| line.trim() == token)
}
