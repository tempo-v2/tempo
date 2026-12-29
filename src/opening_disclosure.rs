//! Opaque comparison basis for opening projections disclosed from one snapshot.
use std::sync::LazyLock;

static KEY: LazyLock<[u8; 32]> = LazyLock::new(rand::random);

/// The same set has the same basis for this process. A restarted process
/// requires a fresh page set. A client cannot derive protected positions
/// from the basis.
pub(crate) fn basis(withheld: &[String]) -> String {
    let mut positions: Vec<&str> = withheld.iter().map(String::as_str).collect();
    positions.sort_unstable();
    positions.dedup();
    let mut digest = blake3::Hasher::new_keyed(&KEY);
    digest.update(b"opening-disclosure-basis-v1");
    for position in positions {
        digest.update(&(position.len() as u64).to_be_bytes());
        digest.update(position.as_bytes());
    }
    digest.finalize().to_hex().to_string()
}

#[derive(Debug)]
pub(crate) struct OpeningAnswerWithheld;

impl std::fmt::Display for OpeningAnswerWithheld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Finish the active Study exercise before viewing or saving these opening moves.",
        )
    }
}

impl std::error::Error for OpeningAnswerWithheld {}
