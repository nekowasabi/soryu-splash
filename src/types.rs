use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SegmentId(pub u32);
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct HistoryVersion(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    #[default]
    High,
    XHigh,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Foreground,
    #[default]
    Normal,
    Background,
}

impl Priority {
    pub(crate) fn rank(self) -> i64 {
        match self {
            Self::Foreground => 2,
            Self::Normal => 1,
            Self::Background => 0,
        }
    }
}
impl Ord for Priority {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank().cmp(&other.rank())
    }
}
impl PartialOrd for Priority {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnEnvelope {
    pub session_id: SessionId,
    pub turn_id: u64,
    pub attempt_id: u32,
    pub base_version: HistoryVersion,
    pub event_seq: u64,
    pub cache_salt: String,
}
impl TurnEnvelope {
    pub fn new(
        session_id: SessionId,
        base_version: HistoryVersion,
        turn_id: u64,
        cache_salt: String,
    ) -> Self {
        Self {
            session_id,
            base_version,
            turn_id,
            cache_salt,
            attempt_id: 0,
            event_seq: 0,
        }
    }
    pub fn child(&self, id: SessionId) -> Self {
        Self::new(id, self.base_version, 0, self.cache_salt.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::{Effort, Priority::*};
    #[test]
    fn heap_order() {
        let mut q = std::collections::BinaryHeap::from([Background, Foreground, Normal]);
        assert_eq!(
            [q.pop(), q.pop(), q.pop()],
            [Some(Foreground), Some(Normal), Some(Background)]
        );
        assert_eq!(Effort::default(), Effort::High);
    }
}
