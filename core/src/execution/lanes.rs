//! Tree lanes, daemon side: how many lanes the machine has and what each one reserves (the
//! faixas-de-arvore-no-broker design, D1/D2/D5/D8).
//!
//! The mirror of the broker's `lane_count` (`scripts/heavy_cost.py`, where the rules are written
//! out) by contract through `core/tests/vectors/lanes.json`, read by both test suites. Pure: no
//! file, clock or database.

/// `L` when none is configured or predicted (D8).
pub const LANE_WEIGHT_DEFAULT: i64 = 2;

/// `(lane count N, effective lane weight L_ef)`, both at least 1.
///
/// `mode` says where `lane_weight` came from: `auto` and `shadow` mean the predicted `L_dyn`,
/// clamped to `[1, capacity]`; `fixed` and anything unknown mean the configured size, where a
/// value below 1 is the default. `_headroom` changes nothing: `capacity` is already the effective
/// one, which carries the measured slack.
pub fn lane_count(
    capacity: i64,
    lane_weight: Option<i64>,
    vip_weight: i64,
    mode: &str,
    _headroom: Option<f64>,
) -> (i64, i64) {
    let capacity = capacity.max(0);
    let free = capacity.saturating_sub(vip_weight.max(0)).max(0);
    let dynamic = matches!(mode, "auto" | "shadow");
    let weight = match lane_weight {
        Some(weight) if dynamic => weight.min(capacity).max(1),
        Some(weight) if weight >= 1 => weight,
        _ => LANE_WEIGHT_DEFAULT,
    };
    if free < 1 {
        return (1, 1);
    }
    let effective = weight.min(free);
    ((free / effective).max(1), effective)
}

/// Whether one more tree may take a lane. The count only sizes new admissions: a capacity drop
/// leaves `active` above `lanes` and nothing is evicted.
pub fn lane_admits(active: i64, lanes: i64) -> bool {
    active < lanes
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[derive(serde::Deserialize)]
    struct Vectors {
        cases: Vec<Case>,
    }

    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        capacity: i64,
        lane_weight: Option<i64>,
        vip_weight: i64,
        mode: String,
        headroom: Option<f64>,
        expect: (i64, i64),
        active: Option<i64>,
        admits: Option<bool>,
    }

    #[test]
    fn lane_count_follows_the_shared_vectors() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/lanes.json");
        let vectors: Vectors = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(!vectors.cases.is_empty());
        for case in vectors.cases {
            let got = lane_count(
                case.capacity,
                case.lane_weight,
                case.vip_weight,
                &case.mode,
                case.headroom,
            );
            assert_eq!(got, case.expect, "{}", case.name);
            if let Some(active) = case.active {
                assert_eq!(
                    Some(lane_admits(active, got.0)),
                    case.admits,
                    "{}",
                    case.name
                );
            }
        }
    }
}
