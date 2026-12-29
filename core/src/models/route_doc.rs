//! `router.yaml` as a settings document. `RouterConfig` holds enums and `&'static str` keys and cannot be
//! serialised; `RouterDoc` holds the same facts as plain strings.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::route_advice::{
    DEFAULT_TIMEOUT_MS, DEFAULT_URL, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, Mode, RouterConfig, Surface,
    is_loopback,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RouterDoc {
    /// `off`, `shadow` or `apply`.
    pub mode: String,
    pub url: String,
    pub timeout_ms: u64,
    pub runners: Vec<String>,
    pub models: BTreeMap<String, Vec<String>>,
    /// Surface name (`runs`, `team`, `council`, `recruit`, `agents`) to mode.
    pub surfaces: BTreeMap<String, String>,
    /// A/B switch of the `runs` surface, 0.0 to 1.0: the share of eligible runs that launch on the advice,
    /// the rest staying on the default. 0 is no A/B.
    pub ab_fraction: f64,
}

impl Default for RouterDoc {
    /// The router off, at the default address.
    fn default() -> Self {
        Self {
            mode: Mode::Off.as_str().to_owned(),
            url: DEFAULT_URL.to_owned(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            runners: Vec::new(),
            models: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            ab_fraction: 0.0,
        }
    }
}

impl RouterDoc {
    /// The configuration this document names, or why it is refused. The prompt's head travels in the request,
    /// so a URL off this machine is refused rather than corrected.
    pub fn to_config(&self) -> Result<RouterConfig, String> {
        let mode = Mode::parse(self.mode.trim())
            .ok_or_else(|| format!("unknown router mode {:?}", self.mode))?;
        if !is_loopback(&self.url) {
            return Err(format!(
                "router url {} is not on this machine; only loopback is allowed",
                self.url
            ));
        }
        if !(0.0..=1.0).contains(&self.ab_fraction) {
            return Err(format!(
                "router ab_fraction {} is outside 0.0..=1.0",
                self.ab_fraction
            ));
        }
        let mut surfaces = BTreeMap::new();
        for (name, value) in &self.surfaces {
            let surface = Surface::ALL
                .into_iter()
                .find(|surface| surface.as_str() == name.as_str())
                .ok_or_else(|| format!("unknown router surface {name}"))?;
            let surface_mode = Mode::parse(value.trim())
                .ok_or_else(|| format!("unknown router mode {value:?} for surface {name}"))?;
            surfaces.insert(surface.as_str(), surface_mode);
        }
        Ok(RouterConfig {
            mode,
            url: self.url.clone(),
            timeout_ms: self.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
            runners: self.runners.clone(),
            models: self.models.clone(),
            surfaces,
            ab_fraction: self.ab_fraction,
        })
    }

    /// The document that names `config`.
    pub fn from_config(config: &RouterConfig) -> Self {
        Self {
            mode: config.mode.as_str().to_owned(),
            url: config.url.clone(),
            timeout_ms: config.timeout_ms,
            runners: config.runners.clone(),
            models: config.models.clone(),
            surfaces: config
                .surfaces
                .iter()
                .map(|(name, mode)| ((*name).to_owned(), mode.as_str().to_owned()))
                .collect(),
            ab_fraction: config.ab_fraction,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::models::route_advice::{DEFAULT_TIMEOUT_MS, DEFAULT_URL, parse_config};

    fn shadow_doc() -> RouterDoc {
        RouterDoc {
            mode: "shadow".to_owned(),
            url: DEFAULT_URL.to_owned(),
            timeout_ms: 5,
            runners: vec!["codex".to_owned()],
            models: BTreeMap::from([("claude".to_owned(), vec!["opus*".to_owned()])]),
            surfaces: BTreeMap::from([("runs".to_owned(), "apply".to_owned())]),
            ab_fraction: 0.0,
        }
    }

    #[test]
    fn the_default_doc_is_the_router_off() {
        let doc = RouterDoc::default();
        assert_eq!(doc.mode, "off");
        assert_eq!(doc.url, DEFAULT_URL);
        assert_eq!(doc.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(doc.to_config(), Ok(RouterConfig::off()));
    }

    #[test]
    fn a_doc_means_what_the_yaml_file_meant() {
        let text = "mode: shadow\ntimeout_ms: 5\nrunners: [codex]\nmodels:\n  claude: [\"opus*\"]\nsurfaces:\n  runs: apply\n";
        let from_file = parse_config(text).expect("the file is valid");
        assert_eq!(shadow_doc().to_config(), Ok(from_file));
    }

    #[test]
    fn the_timeout_is_clamped() {
        let config = shadow_doc().to_config().unwrap();
        assert_eq!(config.timeout_ms, 100, "5 ms is raised to the minimum");
        let slow = RouterDoc {
            timeout_ms: 999_999,
            ..shadow_doc()
        };
        assert_eq!(slow.to_config().unwrap().timeout_ms, 10_000);
    }

    #[test]
    fn from_config_inverts_to_config() {
        let config = shadow_doc().to_config().unwrap();
        let doc = RouterDoc::from_config(&config);
        assert_eq!(doc.mode, "shadow");
        assert_eq!(doc.timeout_ms, 100);
        assert_eq!(doc.surfaces.get("runs").map(String::as_str), Some("apply"));
        assert_eq!(doc.to_config(), Ok(config));
    }

    #[test]
    fn an_ab_fraction_outside_zero_to_one_is_refused() {
        assert_eq!(RouterDoc::default().ab_fraction, 0.0);
        for ab_fraction in [-0.1, 1.5, f64::NAN] {
            let doc = RouterDoc {
                ab_fraction,
                ..RouterDoc::default()
            };
            assert!(doc.to_config().unwrap_err().contains("ab_fraction"));
        }
        let half = RouterDoc {
            ab_fraction: 0.5,
            ..shadow_doc()
        };
        let config = half.to_config().unwrap();
        assert_eq!(RouterDoc::from_config(&config).ab_fraction, 0.5);
    }

    #[test]
    fn a_router_off_this_machine_is_refused() {
        let doc = RouterDoc {
            url: "http://example.com:8080".to_owned(),
            ..RouterDoc::default()
        };
        let why = doc.to_config().unwrap_err();
        assert!(why.contains("only loopback is allowed"), "{why}");
    }

    #[test]
    fn an_unknown_mode_or_surface_is_refused() {
        let bad_mode = RouterDoc {
            mode: "sometimes".to_owned(),
            ..RouterDoc::default()
        };
        assert!(
            bad_mode
                .to_config()
                .unwrap_err()
                .contains("unknown router mode")
        );
        let bad_surface = RouterDoc {
            surfaces: BTreeMap::from([("kitchen".to_owned(), "apply".to_owned())]),
            ..RouterDoc::default()
        };
        assert!(
            bad_surface
                .to_config()
                .unwrap_err()
                .contains("unknown router surface kitchen")
        );
        let bad_surface_mode = RouterDoc {
            surfaces: BTreeMap::from([("runs".to_owned(), "maybe".to_owned())]),
            ..RouterDoc::default()
        };
        assert!(
            bad_surface_mode
                .to_config()
                .unwrap_err()
                .contains("for surface runs")
        );
    }

    #[test]
    fn the_agents_surface_is_accepted() {
        let doc = RouterDoc {
            surfaces: BTreeMap::from([("agents".to_owned(), "shadow".to_owned())]),
            ..RouterDoc::default()
        };
        let config = doc.to_config().expect("agents is a known surface");
        assert_eq!(config.mode_for(Surface::Agents), Mode::Shadow);
    }

    #[test]
    fn an_absent_agents_surface_inherits_the_global_mode() {
        let doc = RouterDoc {
            mode: "apply".into(),
            ..RouterDoc::default()
        };
        assert_eq!(
            doc.to_config().unwrap().mode_for(Surface::Agents),
            Mode::Apply
        );
    }

    #[test]
    fn the_default_url_is_the_one_the_router_listens_on() {
        assert_eq!(RouterDoc::default().url, "http://127.0.0.1:8080");
    }

    #[test]
    fn a_mode_with_spaces_around_it_is_trimmed() {
        let doc = RouterDoc {
            mode: " shadow ".to_owned(),
            ..RouterDoc::default()
        };
        assert_eq!(doc.to_config().unwrap().mode.as_str(), "shadow");
    }

    #[test]
    fn an_unknown_key_is_refused_when_a_body_is_read_strictly() {
        let body = serde_json::json!({"mode": "off", "colour": "blue"});
        let error = serde_json::from_value::<RouterDoc>(body)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown field"), "{error}");
    }
}
