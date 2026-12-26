//! Published comparison values shared by preparation and issuance.
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize, Debug)]
pub(crate) struct Board {
    pub position: String,
    pub fen: String,
    pub answer: String,
    pub version: String,
    pub repertoire: String,
    pub confused: bool,
    pub epoch: i64,
    pub reset: i64,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub(crate) struct Pair {
    pub id: String,
    pub evidence: String,
    pub color: String,
    pub boards: [Board; 2],
}
