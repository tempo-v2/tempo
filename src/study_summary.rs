use serde::Serialize;

/// The three display counts. This carries no information about selection order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryBucket {
    New,
    Reviews,
    Immediate,
}

impl SummaryBucket {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reviews => "reviews",
            Self::Immediate => "immediate",
        }
    }

    pub(crate) fn from_key(value: &str) -> Option<Self> {
        match value {
            "new" => Some(Self::New),
            "reviews" => Some(Self::Reviews),
            "immediate" => Some(Self::Immediate),
            _ => None,
        }
    }
}
