//! Task metrics (migration 0333): tasks with request→integration timestamps, the owner's
//! interventions classified by kind, and per-window aggregates of the four metrics that judge a
//! workflow change. Pure and generic: no project-specific key, no vocabulary baked in.

pub mod ingest;
pub mod model;
pub mod reads;
