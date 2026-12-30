use anyhow::{Result, ensure};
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sampling {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) top_k: Option<u32>,
}
impl Sampling {
    pub fn validate(&self) -> Result<()> {
        if let Some(v) = self.temperature {
            ensure!(v.is_finite() && v >= 0.0, "invalid temperature");
        }
        if let Some(v) = self.top_p {
            ensure!(v.is_finite() && v > 0.0 && v <= 1.0, "invalid top_p");
        }
        Ok(())
    }
    pub fn overlay(&self, other: &Self) -> Self {
        Self {
            temperature: other.temperature.or(self.temperature),
            top_p: other.top_p.or(self.top_p),
            top_k: other.top_k.or(self.top_k),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none() && self.top_p.is_none() && self.top_k.is_none()
    }
    // Why: Only specified fields belong in a request body; unset fields stay absent so defaults remain unchanged.
    pub fn apply(&self, body: &mut serde_json::Value) {
        if let Some(v) = self.temperature {
            body["temperature"] = serde_json::json!(v);
        }
        if let Some(v) = self.top_p {
            body["top_p"] = serde_json::json!(v);
        }
        if let Some(v) = self.top_k {
            body["top_k"] = serde_json::json!(v);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    #[default]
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
    use super::{Effort, Priority::*, Sampling};
    #[test]
    #[allow(clippy::type_complexity)]
    fn sampling_omits_unset_fields_and_validates() {
        let empty = Sampling::default();
        assert_eq!(serde_json::to_value(empty).unwrap(), serde_json::json!({}));
        let full = Sampling {
            temperature: Some(1.0),
            top_p: Some(0.95),
            top_k: Some(64),
        };
        assert!(full.validate().is_ok());
        assert_eq!(
            serde_json::to_value(full).unwrap(),
            serde_json::json!({"temperature":1.0,"top_p":0.95,"top_k":64})
        );
        let cases: [(Option<f64>, Option<f64>, Option<u32>, bool); 9] = [
            (Some(-0.1), None, None, false),
            (Some(f64::INFINITY), None, None, false),
            (Some(f64::NAN), None, None, false),
            (Some(3.0), None, None, true),
            (None, Some(0.0), None, false),
            (None, Some(1.1), None, false),
            (None, Some(f64::NAN), None, false),
            (None, Some(1.0), None, true),
            (None, None, Some(0), true),
        ];
        for (temperature, top_p, top_k, ok) in cases {
            let built = Sampling {
                temperature,
                top_p,
                top_k,
            };
            assert_eq!(built.validate().is_ok(), ok);
        }
        let mut body = serde_json::json!({"temperature": 0});
        full.apply(&mut body);
        assert_eq!(
            body,
            serde_json::json!({"temperature":1.0,"top_p":0.95,"top_k":64})
        );
        let mut body = serde_json::json!({"temperature": 0});
        empty.apply(&mut body);
        assert_eq!(body, serde_json::json!({"temperature": 0}));
    }
    #[test]
    fn sampling_overlay_keeps_parent_and_overrides_only_specified() {
        let parent = Sampling {
            temperature: Some(0.5),
            top_p: Some(0.9),
            top_k: Some(32),
        };
        let child = Sampling {
            temperature: Some(1.0),
            top_p: None,
            top_k: None,
        };
        let merged = parent.overlay(&child);
        assert_eq!(merged.temperature, Some(1.0));
        assert_eq!(merged.top_p, Some(0.9));
        assert_eq!(merged.top_k, Some(32));
        assert!(parent.overlay(&Sampling::default()) == parent);
    }
    #[test]
    fn heap_order() {
        let mut q = std::collections::BinaryHeap::from([Background, Foreground, Normal]);
        assert_eq!(
            [q.pop(), q.pop(), q.pop()],
            [Some(Foreground), Some(Normal), Some(Background)]
        );
        assert_eq!(Effort::default(), Effort::XHigh);
    }
}
