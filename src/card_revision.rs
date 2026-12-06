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

pub(crate) fn capture_feedback_version(answers: &[String]) -> anyhow::Result<String> {
    // Existing single-answer feedback is already archived at this address.
    if answers.len() == 1 {
        return Ok(String::new());
    }
    Ok(tactic_version(None, &serde_json::to_string(answers)?))
}
