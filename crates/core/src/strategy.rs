use serde::{Deserialize, Serialize};

/// How a pool picks one of its candidate endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    #[default]
    RoundRobin,
    Random,
    LeastUsed,
    Weighted,
    Sticky,
    Latency,
    Session,
}
