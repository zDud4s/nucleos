//! A scriptable [`Probe`] for tests.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Probe, ProbeClass, Sample, SeriesId};

/// The source of every sample a [`FakeProbe`] yields.
pub const SOURCE_FAKE: &str = "fake";

/// What one call to [`Probe::sample`] yields: per series, a value or the reason there is none.
pub type Step = Vec<(SeriesId, Result<f64, String>)>;

/// Plays its steps in order, one per `sample` call, then repeats the last one. With no steps it
/// yields nothing.
pub struct FakeProbe {
    name: &'static str,
    class: ProbeClass,
    steps: VecDeque<Step>,
    calls: Arc<AtomicUsize>,
}

impl FakeProbe {
    pub fn new(name: &'static str, class: ProbeClass) -> Self {
        Self {
            name,
            class,
            steps: VecDeque::new(),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn then(mut self, step: Step) -> Self {
        self.steps.push_back(step);
        self
    }

    /// A counter of `sample` calls that stays readable after the probe is boxed and moved.
    pub fn calls(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.calls)
    }
}

impl Probe for FakeProbe {
    fn name(&self) -> &'static str {
        self.name
    }

    fn class(&self) -> ProbeClass {
        self.class
    }

    fn sample(&mut self, at: i64) -> Vec<Sample> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let step = if self.steps.len() > 1 {
            self.steps.pop_front()
        } else {
            self.steps.front().cloned()
        };
        step.unwrap_or_default()
            .into_iter()
            .map(|(series, reading)| match reading {
                Ok(value) => Sample::known(series, value, at, SOURCE_FAKE),
                Err(reason) => Sample::unknown(series, at, SOURCE_FAKE, reason),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::probe::series;

    #[test]
    fn plays_the_script_then_repeats_the_last_step() {
        let cpu = SeriesId::global(series::CPU_PCT);
        let fake = FakeProbe::new("cpu", ProbeClass::Fast)
            .then(vec![(cpu.clone(), Ok(10.0))])
            .then(vec![(cpu, Err("gone".to_string()))]);
        let calls = fake.calls();
        let mut probe: Box<dyn Probe> = Box::new(fake);

        assert_eq!(probe.sample(1)[0].value, Some(10.0));
        for at in [2, 3] {
            let sample = probe.sample(at).remove(0);
            assert_eq!((sample.value, sample.at), (None, at));
            assert_eq!(sample.reason.as_deref(), Some("gone"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
