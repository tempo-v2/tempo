//! Stable authored-content revision keys shared by Study and Catalog.
pub(crate) fn opening_version(epoch: i64, answer: &str) -> String {
    format!("opening:{epoch}:{answer}")
}

pub(crate) fn tactic_version(full: Option<&str>, answers: &str) -> String {
    match full {
        Some(version) => format!("puzzle:{version}"),
        None => format!("single:{}", blake3::hash(answers.as_bytes()).to_hex()),
    }
}
